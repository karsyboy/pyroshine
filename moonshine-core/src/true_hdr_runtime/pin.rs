//! The one release of NVIDIA's runtime that Pyroshine downloads.
//!
//! To move to another release, change everything in this file together. The
//! loader (`true_hdr/vfx.rs`) accepts one version of the VFX ABI, so check that
//! as well. The ignored test `the_real_runtime_is_downloaded_and_unpacked`
//! compares all of this with what NVIDIA's server has.

use super::{Pin, PinnedFile};

const VERSION: &str = "0.2.1.0";
const URL: &str =
	"https://pypi.nvidia.com/nvidia-vfx/nvidia_vfx-0.2.1.0-cp312-abi3-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl";
const SIZE: u64 = 443_934_231;
const SHA256: &str = "ade6f9191d43cf9d94d9e950cc11e38c3a790788f85b4565df8ceb578baf37e8";

/// Path in the wheel, size and SHA-256.
type File = (&'static str, u64, &'static str);

/// What TrueHDR needs, in the order in which it is loaded: each library after
/// those that it names. The wheel's other effects and Python files are left out.
const LIBRARIES: &[File] = &[
	(
		"nvidia_vfx.libs/libcudart-256e6409.so.12.9.79",
		2_115_321,
		"f7d7885be683ed3cccb2571db2a83af2d9cd8e3e0dcf3841b3a37c489e8ee2df",
	),
	(
		"nvvfx/libs/libnppc.so.12",
		1_656_080,
		"69c1468de02b2951a3c9755a76b8246b83fbf4d8f137fd1e843767a76c344ae7",
	),
	(
		"nvvfx/libs/libnppial.so.12",
		22_046_288,
		"d37c9d285930dca5da32ccce15594bccdadde6da71fd1c297f79d7b435b50ce6",
	),
	(
		"nvvfx/libs/libnppicc.so.12",
		9_373_288,
		"bc1f7c1797fda52d0b333f91d65af2add1deeaa0e4cf5b5ae8a58e1d54117fe2",
	),
	(
		"nvvfx/libs/libnppidei.so.12",
		13_633_464,
		"8397ce991612229cf673dce3b594187c61ada782d5cf61f4a7212cdd84e1e552",
	),
	(
		"nvvfx/libs/libnppif.so.12",
		128_498_536,
		"983ccd38f351d05480d354971cfb7ea02ad49e69f431939b47678f259429700f",
	),
	(
		"nvvfx/libs/libnppig.so.12",
		55_871_152,
		"f24d72d82ceea1b0833a2429cebd6903f0d9ca961841ee413cf6bdea7d0d1129",
	),
	(
		"nvvfx/libs/libnppim.so.12",
		13_248_104,
		"e7f5b8930edfa15edf44cc73271dc6c1ea491b49aa9449aa78350dfab8e36b01",
	),
	(
		"nvvfx/libs/libnppist.so.12",
		49_739_688,
		"adcaf330d4ba448d5b9f9e8e269d97e05e9c888720ee19cbbd484170fb59ac36",
	),
	(
		"nvvfx/libs/libnppitc.so.12",
		6_686_096,
		"cb0bbbc4d1f08d30bfedde3a862be3a20426e6fdc45636c822fd1bf7ebe32ae9",
	),
	(
		"nvvfx/libs/libcudnn.so.9",
		125_136,
		"947352ab457779068ab09bb36712cbe61329821171bb3a80f6a6abbc6f4382dc",
	),
	(
		"nvvfx/libs/libNVCVImage.so",
		5_554_096,
		"ee8a1f2b2f6bebb4f199397b9a6eaee54662a4c8768bee20243d2039d418d423",
	),
	(
		"nvvfx/libs/libnvngxruntime.so",
		79_776,
		"4279a4595247e4bbc0b67cc6bc243c66875bf5797741be4e12b0c6f4d844b3fc",
	),
	(
		"nvvfx/libs/libVideoFXLocal.so",
		4_198_913,
		"67d8a5758bb83779f0d32cd7250a28a1f450cfb48a652f788b19b2ef05dfad97",
	),
	(
		"nvvfx/libs/libVideoFX.so",
		4_198_073,
		"7f713fca0ed82cccbd74a027e9cc1dfb13b2e13cb76678173882c0e73170f845",
	),
	(
		"nvvfx/libs/libnvVFXTrueHDR.so",
		4_199_393,
		"7b048a59dbb75028efabce570046d52c2a2f84afa54b6dea96a5b73b9882991b",
	),
	(
		"nvvfx/libs/libnvidia-ngx-truehdr.so.1.2.3",
		3_915_288,
		"f50e63dca075cb4c9ca8b40647f6c2ad959c64a35207b429c7f485aa927ab963",
	),
];

/// The terms and notices that come with them.
const LICENSES: &[File] = &[
	(
		"nvidia_vfx-0.2.1.0.dist-info/licenses/packaging/NVIDIA-Open-Model-License-Agreements-24-10-2025.pdf",
		79_005,
		"4d2fb590aa9b30c47f2058bff17291df7fa2aa0c1bd775a20703da9bb267cfab",
	),
	(
		"nvidia_vfx-0.2.1.0.dist-info/licenses/packaging/NVIDIA-Software-License-Agreement-2025.05.05.pdf",
		186_823,
		"887d7381eed7cd2e6d9fbfa9c9bbda4e32df20bf506cff79dc5c8dae20ccc531",
	),
	(
		"nvidia_vfx-0.2.1.0.dist-info/licenses/packaging/THIRD_PARTY.md",
		13_210,
		"2a19287af2bfb99b5017a09ab67f6fb084e591013b6d50ef89b847904eddd41e",
	),
	(
		"nvidia_vfx-0.2.1.0.dist-info/licenses/packaging/ThirdPartyLicenses_VFX_SDK.txt",
		1_383_377,
		"207b323c79c8d73a1570378597b77dd6ce15d05d0391d9c4d1aef628490bbe70",
	),
	(
		"nvidia_vfx-0.2.1.0.dist-info/licenses/packaging/product-specific-terms-for-nvidia-ai-products-2025.05.05.pdf",
		66_627,
		"5c755ab1145deb6ce422c2d376f4c3adb55da9f6f2492f35e6d4759e7e3e5499",
	),
];

/// Where NVIDIA publishes those terms.
pub(crate) const TERMS: &[(&str, &str)] = &[
	(
		"NVIDIA Software License Agreement",
		"https://www.nvidia.com/en-us/agreements/enterprise-software/nvidia-software-license-agreement/",
	),
	(
		"Product-Specific Terms for NVIDIA AI Products",
		"https://www.nvidia.com/en-us/agreements/enterprise-software/product-specific-terms-for-ai-products/",
	),
	(
		"NVIDIA Open Model License",
		"https://www.nvidia.com/en-us/agreements/enterprise-software/nvidia-open-model-license/",
	),
];

pub(super) fn nvidia() -> Pin {
	let files = |files: &[File]| {
		files
			.iter()
			.map(|&(path, size, sha256)| PinnedFile {
				path: path.into(),
				size,
				sha256: sha256.into(),
			})
			.collect()
	};
	Pin {
		version: VERSION.into(),
		url: URL.parse().expect("the pinned address is valid"),
		size: SIZE,
		sha256: SHA256.into(),
		libraries: files(LIBRARIES),
		licenses: files(LICENSES),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::path::{Component, Path};

	#[test]
	fn the_pin_is_well_formed() {
		let is_hash =
			|text: &str| text.len() == 64 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
		let pin = nvidia();
		assert_eq!(pin.url.scheme(), "https");
		assert!(pin.url.as_str().contains(&format!("nvidia_vfx-{}-", pin.version)));
		assert!(pin.version.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.'));
		assert!(is_hash(&pin.sha256) && pin.size > 0);
		assert_eq!((pin.libraries.len(), pin.licenses.len()), (17, 5));
		let mut paths = std::collections::HashSet::new();
		for file in pin.files() {
			assert!(is_hash(&file.sha256) && file.size > 0, "{}", file.path);
			assert!(paths.insert(&file.path), "{} is there twice", file.path);
			assert!(
				Path::new(&file.path)
					.components()
					.all(|part| matches!(part, Component::Normal(_))),
				"{}",
				file.path
			);
		}
		assert!(paths.contains(&super::super::CORE_LIBRARY.to_string()));
		for (_, url) in TERMS {
			assert!(url.starts_with("https://www.nvidia.com/"), "{url}");
		}
	}
}
