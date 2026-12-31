fn main() {
	println!("cargo:rustc-check-cfg=cfg(foundation_dolby)");
	let source = "src/session/stream/audio/dolby/dolby.c";
	println!("cargo:rerun-if-changed={source}");
	// Use the headers for the local FFmpeg ABI, but load its libraries at runtime.
	// An absent FFmpeg installation must not break the other audio codecs.
	let headers = |library, minimum| {
		pkg_config::Config::new()
			.cargo_metadata(false)
			.atleast_version(minimum)
			.probe(library)
	};
	if let (Ok(codec), Ok(util)) = (headers("libavcodec", "59"), headers("libavutil", "57")) {
		cc::Build::new()
			.file(source)
			.includes(codec.include_paths)
			.includes(util.include_paths)
			.compile("moonshine_foundation_dolby");
		println!("cargo:rustc-cfg=foundation_dolby");
	}
}
