"""Exercise patch replay and drift detection against local upstream fixtures."""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

SCRIPTS = Path(__file__).resolve().parent


class VendorDependencyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "fork"
        self.upstream = Path(self.temp.name) / "upstream"
        self.upstream.mkdir()
        self.root.mkdir()
        (self.root / "scripts").mkdir()
        for name in ("vendor-dependency.sh", "vendor-pixelforge.sh", "check-vendor-pins.py"):
            shutil.copy2(SCRIPTS / name, self.root / "scripts" / name)
        for name in ("benches", "src", "shader", "tests"):
            (self.upstream / name).mkdir()
            (self.upstream / name / "file").write_text("upstream\n")
        (self.upstream / "Cargo.toml").write_text('[package]\nname = "pixelforge"\nversion = "0.9.1"\n')
        for name in ("LICENSE", "README.md", "CHANGELOG.md"):
            (self.upstream / name).write_text("upstream\n")
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.git("tag", "v0.9.1")
        self.commit = self.git("rev-parse", "HEAD").strip()
        self.vendor = self.root / "vendor/pixelforge"
        self.vendor.mkdir(parents=True)
        (self.vendor / "LOCAL_CHANGES.md").write_text("maintained notes\n")
        self.patches = self.root / "vendor/pixelforge-patches"
        self.patches.mkdir()
        (self.patches / "UPSTREAM").write_text(f"commit {self.commit}\ndescribe v0.9.1\n")
        (self.root / "moonshine-core").mkdir()
        (self.root / "moonshine-core/Cargo.toml").write_text(
            '[dependencies]\npixelforge = { git = "https://github.com/hgaiser/pixelforge", tag = "v0.9.1" }\n')
        (self.root / "Cargo.toml").write_text(
            '[patch."https://github.com/hgaiser/pixelforge"]\npixelforge = { path = "vendor/pixelforge" }\n')
        (self.root / "Cargo.lock").write_text('[[package]]\nname = "pixelforge"\nversion = "0.9.1"\n')

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.upstream), *args], text=True)

    def run_vendor(self, *args, success=True):
        result = subprocess.run(
            ["bash", str(self.root / "scripts/vendor-pixelforge.sh"), *args,
             "--source", str(self.upstream)], capture_output=True, text=True)
        if success:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def add_patch(self):
        (self.upstream / "src/file").write_text("patched\n")
        patch = self.git("diff")
        (self.patches / "0001-change.patch").write_text(patch)
        self.git("checkout", "--", "src/file")

    def test_replay_is_repeatable_and_notes_survive(self):
        self.add_patch()
        self.run_vendor()
        self.run_vendor("--check")
        self.assertEqual((self.vendor / "src/file").read_text(), "patched\n")
        self.assertEqual((self.vendor / "LOCAL_CHANGES.md").read_text(), "maintained notes\n")
        self.run_vendor()
        self.run_vendor("--check")

    def test_empty_patch_series(self):
        self.run_vendor()
        self.assertIn("0 patch(es)", self.run_vendor("--check").stdout)

    def test_detects_source_and_nested_notes_drift(self):
        self.run_vendor()
        (self.vendor / "src/LOCAL_CHANGES.md").write_text("untracked source\n")
        self.run_vendor("--check", success=False)
        (self.vendor / "src/LOCAL_CHANGES.md").unlink()
        (self.vendor / "src/file").write_text("drift\n")
        self.run_vendor("--check", success=False)

    def test_conflict_does_not_replace_vendor_or_pin(self):
        self.add_patch()
        self.run_vendor()
        pin = (self.patches / "UPSTREAM").read_bytes()
        (self.patches / "0001-change.patch").write_text("invalid patch\n")
        self.run_vendor(success=False)
        self.assertEqual((self.vendor / "src/file").read_text(), "patched\n")
        self.assertEqual((self.patches / "UPSTREAM").read_bytes(), pin)

    def test_rejects_cargo_pin_mismatch(self):
        self.run_vendor()
        manifest = self.root / "moonshine-core/Cargo.toml"
        manifest.write_text(manifest.read_text().replace("v0.9.1", "v0.10.0"))
        self.assertIn("must agree", self.run_vendor("--check", success=False).stderr)

    def test_detects_executable_mode_drift(self):
        self.run_vendor()
        (self.vendor / "shader/file").chmod(0o755)
        self.run_vendor("--check", success=False)

    def test_applies_numbered_patches_in_order(self):
        self.add_patch()
        (self.upstream / "src/file").write_text("patched\n")
        self.git("add", ".")
        self.git("commit", "-qm", "first patch")
        (self.upstream / "src/file").write_text("second patch\n")
        (self.patches / "0002-change.patch").write_text(self.git("diff"))
        self.run_vendor()
        self.run_vendor("--check")
        self.assertEqual((self.vendor / "src/file").read_text(), "second patch\n")

    def test_rejects_unknown_options(self):
        self.run_vendor("--chek", success=False)

    def test_has_no_generated_files_to_record(self):
        self.assertIn("no generated files", self.run_vendor("--update-generated", success=False).stderr)


class GeneratedFileTests(unittest.TestCase):
    """PyroWave's shader headers: kept in the tree, left out of the patches."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve() / "fork"
        self.upstream = Path(self.temp.name).resolve() / "upstream"
        (self.root / "scripts").mkdir(parents=True)
        for name in ("vendor-dependency.sh", "vendor-pyrowave.sh", "vendor-generated.py", "check-vendor-pins.py"):
            shutil.copy2(SCRIPTS / name, self.root / "scripts" / name)

        files = ["CMakeLists.txt", "LICENSE", "README.md", "bitstream/file", "com_ptr.hpp",
                 "checkout_granite.sh", "encode_desktop.cpp", "link.T", "patches/granite.patch",
                 "pkg-config/file", "pyrowave-shared.def", "pyrowave.h", "pyrowave_c.cpp",
                 "pyrowave_common.hpp", "slangmosh.sh", "tests/file", "yuv4mpeg.cpp", "yuv4mpeg.hpp",
                 "shaders/unused.comp", "shaders/slangmosh.hpp", "shaders/slangmosh_scaler.hpp"]
        contents = dict.fromkeys(files, "upstream\n") | {
            "shaders/slangmosh.json": json.dumps({"shaders": [{"name": "a", "path": "a.comp"}]}),
            "shaders/a.comp": '#include "outer.h"\n',
            "shaders/outer.h": '#include "inner.h"\n',
            "shaders/inner.h": "upstream\n",
        }
        for name, content in contents.items():
            path = self.upstream / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        self.git("init", "-q")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        commit = self.git("rev-parse", "HEAD").strip()

        self.vendor = self.root / "vendor/pyrowave"
        self.header = self.vendor / "shaders/slangmosh.hpp"
        self.header.parent.mkdir(parents=True)
        self.header.write_text("ours\n")
        (self.vendor / "shaders/slangmosh_scaler.hpp").write_text("our scaler\n")
        (self.vendor / "LOCAL_CHANGES.md").write_text("maintained notes\n")
        self.patches = self.root / "vendor/pyrowave-patches"
        self.patches.mkdir()
        self.manifest = self.patches / "GENERATED"
        (self.patches / "UPSTREAM").write_text(f"commit {commit}\ndescribe {commit[:7]}\n")
        rust = self.root / "moonshine-core/src/session/stream/video/pyrowave.rs"
        rust.parent.mkdir(parents=True)
        rust.write_text(f'SOURCE_REVISION: &str = "{commit}"\n'
                        'SOURCE_URL: &str = "https://github.com/Themaister/pyrowave"\n')
        (self.root / "nix").mkdir()
        (self.root / "nix/pyrowave.nix").write_text(f'upstreamRevision = "{commit}"\n')

        self.run_vendor()
        self.run_vendor("--update-generated")

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.upstream), *args], text=True)

    def run_vendor(self, *args, success=True):
        result = subprocess.run(
            ["bash", str(self.root / "scripts/vendor-pyrowave.sh"), *args,
             "--source", str(self.upstream)], capture_output=True, text=True)
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        return result

    def write_patch(self, number, name):
        """Add a patch that changes one upstream file."""
        (self.upstream / name).write_text("patched\n")
        (self.patches / f"{number:04}-change.patch").write_text(self.git("diff"))
        self.git("checkout", "--", name)

    def test_tree_keeps_the_committed_header(self):
        self.write_patch(1, "pyrowave_c.cpp")
        self.run_vendor()
        self.run_vendor("--check")
        self.assertEqual((self.vendor / "pyrowave_c.cpp").read_text(), "patched\n")
        self.assertEqual(self.header.read_text(), "ours\n")

    def test_rejects_a_patch_with_a_generated_file(self):
        self.write_patch(1, "shaders/slangmosh.hpp")
        for args in ((), ("--check",)):
            self.assertIn("0001-change.patch changes the generated file shaders/slangmosh.hpp",
                          self.run_vendor(*args, success=False).stderr)
        self.assertEqual(self.header.read_text(), "ours\n")

    def test_missing_header_does_not_fall_back_to_upstream(self):
        self.header.unlink()
        self.assertIn("restore it from Git", self.run_vendor(success=False).stderr)
        self.assertFalse(self.header.exists())

    def test_check_fails_when_an_input_changes_without_the_header(self):
        # An include of an include, the command and a Granite patch.
        cases = {"shaders/inner.h": "slangmosh.hpp", "slangmosh.sh": "slangmosh.hpp",
                 "patches/granite.patch": "slangmosh_scaler.hpp"}
        for name, header in cases.items():
            with self.subTest(name):
                self.write_patch(1, name)
                self.assertIn("--check fails until", self.run_vendor().stderr)
                error = self.run_vendor("--check", success=False).stderr
                self.assertIn(f"shaders/{header} may be stale, because its inputs changed: {name}.", error)

    def test_check_ignores_a_shader_that_is_not_an_input(self):
        self.write_patch(1, "shaders/unused.comp")
        self.run_vendor()
        self.run_vendor("--check")

    def test_check_fails_when_the_header_changes_without_the_manifest(self):
        self.header.write_text("edited\n")
        self.assertIn("shaders/slangmosh.hpp changed, but its inputs did not",
                      self.run_vendor("--check", success=False).stderr)
        self.run_vendor("--update-generated")
        self.run_vendor("--check")

    def test_check_detects_header_mode_drift(self):
        self.header.chmod(0o755)
        self.run_vendor("--check", success=False)

    def test_check_needs_the_manifest(self):
        self.manifest.unlink()
        self.assertIn("not in the manifest", self.run_vendor("--check", success=False).stderr)

    def test_recording_an_unchanged_header_is_pointed_out(self):
        self.write_patch(1, "shaders/a.comp")
        self.run_vendor()
        self.assertIn("note: the inputs of shaders/slangmosh.hpp changed",
                      self.run_vendor("--update-generated").stdout)
        self.run_vendor("--check")


if __name__ == "__main__":
    unittest.main()
