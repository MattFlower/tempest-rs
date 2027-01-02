"""Tests for scripts/install-hc.sh with stand-ins for curl and hc."""

import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "install-hc.sh"


class InstallHc(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        self.home = self.dir / "home"
        self.home.mkdir()
        self.bin_dir = self.home / ".local" / "bin"
        self.tools = self.dir / "tools"
        self.tools.mkdir()
        self.curl_log = self.dir / "curl.log"
        self.installer_body = self.dir / "installer.sh"
        self.installer_body.write_text("#!/bin/sh\nexit 1\n")

        curl = self.tools / "curl"
        curl.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            'echo "$*" >> "$FAKE_CURL_LOG"\n'
            'out=""\n'
            'while [ "$#" -gt 0 ]; do\n'
            '  if [ "$1" = "-o" ]; then out="$2"; shift 2; else shift; fi\n'
            "done\n"
            'cp "$FAKE_INSTALLER" "$out"\n'
        )
        curl.chmod(0o755)

        # Keep standard POSIX utilities (awk, grep, mktemp, rm, sh) on PATH
        # without picking up any real hc installed on the host.
        self.env = {
            "PATH": f"{self.tools}:/usr/bin:/bin",
            "HOME": str(self.home),
            "TMPDIR": str(self.dir),
            "FAKE_CURL_LOG": str(self.curl_log),
            "FAKE_INSTALLER": str(self.installer_body),
        }

    def write_hc(self, version_output: str, directory: Path | None = None):
        target_dir = directory or self.bin_dir
        target_dir.mkdir(parents=True, exist_ok=True)
        hc = target_dir / "hc"
        hc.write_text(f"#!/bin/sh\necho '{version_output}'\n")
        hc.chmod(0o755)
        return hc

    def set_installer(self, version_to_install: str):
        self.installer_body.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            'mkdir -p "$HC_INSTALL_DIR"\n'
            'cat > "$HC_INSTALL_DIR/hc" <<EOF\n'
            "#!/bin/sh\n"
            f"echo 'hc {version_to_install}'\n"
            "EOF\n"
            'chmod 755 "$HC_INSTALL_DIR/hc"\n'
            'printf \'%s\\n\' "$HC_VERSION" > "$TMPDIR/installed-version.txt"\n'
        )

    def run_script(self, *args, extra_env=None):
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_prints_pinned_version(self):
        result = self.run_script("--version")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(result.stdout.strip(), r"^\d+\.\d+\.\d+$")
        self.assertFalse(self.curl_log.exists())

    def test_skips_download_when_pinned_version_already_installed(self):
        pinned = self.run_script("--version").stdout.strip()
        self.write_hc(f"hc {pinned}")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"hc {pinned}")
        self.assertFalse(self.curl_log.exists())

    def test_skips_download_when_newer_version_already_installed(self):
        self.write_hc("hc 9.9.9")
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "hc 9.9.9")
        self.assertFalse(self.curl_log.exists())

    def test_installs_when_hc_is_missing(self):
        pinned = self.run_script("--version").stdout.strip()
        self.set_installer(pinned)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"hc {pinned}")
        self.assertTrue(self.curl_log.exists())
        self.assertEqual((self.dir / "installed-version.txt").read_text().strip(), pinned)

    def test_upgrades_when_installed_hc_is_older(self):
        pinned = self.run_script("--version").stdout.strip()
        self.write_hc("hc 0.1.9")
        self.set_installer(pinned)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"hc {pinned}")
        self.assertTrue(self.curl_log.exists())

    def test_replaces_dangling_symlink(self):
        pinned = self.run_script("--version").stdout.strip()
        self.bin_dir.mkdir(parents=True, exist_ok=True)
        (self.bin_dir / "hc").symlink_to(self.home / ".local/share/herdr-core/missing")
        self.set_installer(pinned)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"hc {pinned}")

    def test_fails_when_installer_leaves_old_version(self):
        self.set_installer("0.1.1")
        result = self.run_script()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected hc >=", result.stderr)

    def test_rejects_invalid_hc_version(self):
        for bad in ["0.1.x", "0.1.22\ndraft", "0.1.22\n", "0.1.22 extra"]:
            result = self.run_script(extra_env={"HC_VERSION": bad})
            self.assertNotEqual(result.returncode, 0, bad)
            self.assertIn("invalid HC_VERSION", result.stderr)
        self.assertFalse(self.curl_log.exists())

    def test_rejects_extra_args_after_version_flag(self):
        result = self.run_script("--version", "unexpected")
        self.assertEqual(result.returncode, 2)
        self.assertIn("Usage:", result.stderr)
        self.assertFalse(self.curl_log.exists())

    def test_reinstalls_when_existing_hc_exits_nonzero(self):
        pinned = self.run_script("--version").stdout.strip()
        self.bin_dir.mkdir(parents=True, exist_ok=True)
        hc = self.bin_dir / "hc"
        hc.write_text(f"#!/bin/sh\necho 'hc {pinned}'\nexit 1\n")
        hc.chmod(0o755)
        self.set_installer(pinned)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), f"hc {pinned}")
        self.assertTrue(self.curl_log.exists())

    def test_fails_when_installed_hc_still_exits_nonzero(self):
        pinned = self.run_script("--version").stdout.strip()
        self.installer_body.write_text(
            "#!/bin/sh\n"
            "set -eu\n"
            'mkdir -p "$HC_INSTALL_DIR"\n'
            'cat > "$HC_INSTALL_DIR/hc" <<EOF\n'
            "#!/bin/sh\n"
            f"echo 'hc {pinned}'\n"
            "exit 1\n"
            "EOF\n"
            'chmod 755 "$HC_INSTALL_DIR/hc"\n'
        )
        result = self.run_script()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected hc >=", result.stderr)

    def test_does_not_echo_extra_lines_from_hc_version(self):
        pinned = self.run_script("--version").stdout.strip()
        self.bin_dir.mkdir(parents=True, exist_ok=True)
        hc = self.bin_dir / "hc"
        hc.write_text(
            "#!/bin/sh\n"
            f"echo 'hc {pinned}'\n"
            "echo 'Authorization: Bearer demo-token-12345'\n"
        )
        hc.chmod(0o755)
        result = self.run_script()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, f"hc {pinned}\n")
        self.assertNotIn("demo-token-12345", result.stdout)
        self.assertNotIn("demo-token-12345", result.stderr)


if __name__ == "__main__":
    unittest.main()
