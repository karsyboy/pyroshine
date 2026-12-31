//! What the packages and the guide for own builds install, against what the server needs.

use std::path::{Path, PathBuf};

fn repository() -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(path: &str) -> String {
	std::fs::read_to_string(repository().join(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
}

/// Each library that the server, Smithay or Vulkan's loader crate opens at run time, and the package that has it:
/// deb, rpm, Arch and Nix.
const RUNTIME_LIBRARIES: [(&str, [&str; 4]); 4] = [
	("libEGL.so.1", ["libegl1", "libglvnd-egl", "libglvnd", "libglvnd"]),
	(
		"libvulkan.so.1",
		["libvulkan1", "vulkan-loader", "vulkan-icd-loader", "vulkan-loader"],
	),
	("libX11.so.6", ["libx11-6", "libX11", "libx11", "libx11"]),
	("libXRes.so.1", ["libxres1", "libXres", "libxres", "libxres"]),
];

/// Libraries that are not hard dependencies: they come with NVIDIA's driver, or are for optional VA-API encoding.
const OPTIONAL_LIBRARIES: [&str; 5] = [
	"libcuda.so.1",
	"libnvidia-encode.so.1",
	"libnvidia-ml.so.1",
	"libva.so.2",
	"libva-drm.so.2",
];

/// The `depends` of one packager in `nfpm.yaml`.
fn depends(nfpm: &str, packager: &str) -> Vec<String> {
	nfpm.lines()
		.skip_while(|line| *line != "overrides:")
		.skip_while(|line| *line != format!("  {packager}:"))
		.skip_while(|line| *line != "    depends:")
		.skip(1)
		.take_while(|line| line.starts_with("     "))
		.filter_map(|line| line.trim().strip_prefix("- ").map(str::to_string))
		.collect()
}

#[test]
fn packages_depend_on_the_libraries_that_are_loaded_at_run_time() {
	let nfpm = read("nfpm.yaml");
	let nix = read("nix/package.nix");
	let (_, rpath) = nix.split_once("lib.makeLibraryPath [").unwrap();
	let rpath: Vec<&str> = rpath.split_once(']').unwrap().0.split_whitespace().collect();
	for (library, [deb, rpm, arch, nixpkgs]) in RUNTIME_LIBRARIES {
		for (packager, package) in [("deb", deb), ("rpm", rpm), ("archlinux", arch)] {
			let depends = depends(&nfpm, packager);
			assert!(
				depends.iter().any(|name| name == package),
				"{packager} needs {package} for {library}: {depends:?}"
			);
		}
		assert!(rpath.contains(&nixpkgs), "Nix needs {nixpkgs} for {library}: {rpath:?}");
	}
}

#[test]
fn every_library_that_is_loaded_at_run_time_is_known_here() {
	fn sources(folder: &Path, found: &mut Vec<PathBuf>) {
		for entry in std::fs::read_dir(folder).unwrap() {
			let path = entry.unwrap().path();
			if path.is_dir() {
				sources(&path, found);
			} else if path.extension().is_some_and(|extension| extension == "rs") {
				found.push(path);
			}
		}
	}
	let mut files = Vec::new();
	sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
	let mut loaded = Vec::new();
	for file in files {
		let text = std::fs::read_to_string(&file).unwrap();
		// Names of libraries in the code, not in comments or messages.
		for literal in text.split('"').skip(1) {
			let name = literal.starts_with("lib") && literal.contains(".so.");
			if name && !literal.contains([' ', ':', '\n']) {
				loaded.push(literal.to_string());
			}
		}
	}
	for own in ["libXRes.so.1", "libX11.so.6", "libva.so.2"] {
		assert!(loaded.iter().any(|name| name == own), "{own} not found: {loaded:?}");
	}
	for name in loaded {
		let known = RUNTIME_LIBRARIES.iter().any(|(library, _)| *library == name)
			|| OPTIONAL_LIBRARIES.contains(&name.as_str())
			// Part of the packages.
			|| name.starts_with("libpyrowave-shared.so")
			// Made up, for a test.
			|| name == "libpyroshine-does-not-exist.so.1";
		assert!(known, "{name} is loaded at run time: add it to the packages, then here");
	}
}

#[test]
fn the_guide_for_own_builds_installs_what_the_packages_install() {
	let nfpm = read("nfpm.yaml");
	let guide = read("docs/BUILDING.md");
	let mut entries = 0;
	for entry in nfpm.split("\n  - src: ").skip(1) {
		let mut lines = entry.lines();
		let source = lines.next().unwrap().trim_start_matches("./");
		let target = lines.find_map(|line| line.trim().strip_prefix("dst: ")).unwrap();
		// The guide builds PyroWave elsewhere, and copies folders as a whole. Licenses have another path on Debian.
		// The largest icon is a link to the web interface's copy in the packages; the guide copies the file.
		let expected = if source.starts_with("dist/icons/") || target.starts_with("/usr/share/icons/hicolor/") {
			"dist/icons/hicolor"
		} else if source.starts_with("target/") || source.starts_with("/usr/") {
			target
		} else {
			source
		};
		assert!(guide.contains(expected), "docs/BUILDING.md does not install {expected}");
		entries += 1;
	}
	assert!(entries > 20, "{entries}");
}
