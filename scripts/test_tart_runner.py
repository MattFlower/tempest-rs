"""Tests for how scripts/tart-runner.sh retries, with stand-ins for its tools.

No VM is started and GitHub is never asked: `gh`, `tart`, `ssh`, `lsof` and
`sleep` are small scripts in a folder at the front of PATH.
"""

import os
import re
import shutil
import signal
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "tart-runner.sh"

BAD_CREDENTIALS = "gh: Bad credentials (HTTP 401)"
# What a rejected token gets once the address has used up its requests.
ANONYMOUS_LIMIT = (
    "gh: API rate limit exceeded for 192.0.2.1. (But here's the good news: "
    "Authenticated requests get a higher rate limit. Check out the "
    "documentation for more details.) (HTTP 403)"
)
# What a login that works gets once it has used up its own.
OWN_LIMIT = "gh: API rate limit exceeded for user ID 1. (HTTP 403)"
BAD_GATEWAY = "gh: Bad Gateway (HTTP 502)"

# Answers the nth request for a token with the nth line of `answers`: "ok", or
# an exit status and what to say. After the last, the login is rejected, which
# ends the script.
GH = r"""
echo "$*" >> "$FAKE/gh.log"
case "$*" in
*registration-token*) ;;
*) echo '{"runners": []}'; exit 0 ;;
esac
n=$(grep -c registration-token "$FAKE/gh.log")
answer=$(sed -n "${n}p" "$FAKE/answers")
[ -n "$answer" ] || answer="1 gh: Bad credentials (HTTP 401)"
if [ "$answer" = ok ]; then echo a-token; exit 0; fi
echo '{"message": "no"}'
echo "${answer#* }" >&2
exit "${answer%% *}"
"""

TART = r"""
echo "$*" >> "$FAKE/tart.log"
case "$1" in
list) echo tempest-ci-base ;;
ip) echo 192.0.2.2 ;;
esac
"""

# The waits between tries are only noted. The script's other, shorter ones, and
# those of a test that is about waiting, are real.
SLEEP = r"""
if [ "$1" -ge 10 ] && [ ! -e "$FAKE/really-sleep" ]; then
  echo "$1" >> "$FAKE/sleep.log"
  exit 0
fi
exec /bin/sleep "$1"
"""


class RunnerLoop(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)
        tools = self.dir / "bin"
        tools.mkdir()
        for name, body in {
            "gh": GH,
            "tart": TART,
            "sleep": SLEEP,
            "ssh": "cat > /dev/null",
            "lsof": "exit 1",
            "jq": "exit 0",
        }.items():
            (tools / name).write_text("#!/bin/sh\n" + body)
            (tools / name).chmod(0o755)
        # There already, so that the script does not go and format one.
        cache = self.dir / "cache"
        cache.mkdir()
        (cache / "slot-1.img").touch()
        self.env = {
            "PATH": f"{tools}:{os.environ['PATH']}",
            "HOME": str(self.dir),
            "TMPDIR": str(self.dir),
            "FAKE": str(self.dir),
            "TEMPEST_TART_CACHE_DIR": str(cache),
            "TEMPEST_RUNNER_NAME": "test",
        }

    def answers(self, *lines):
        (self.dir / "answers").write_text("".join(f"{line}\n" for line in lines))

    def start(self, *args):
        # A session of its own, so that a test can press Ctrl-C in it. A shell
        # that runs these tests in the background has them ignore Ctrl-C, and
        # bash cannot take that back.
        process = subprocess.Popen(
            [str(SCRIPT), "run", *args],
            env=self.env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
            preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL),
        )
        self.addCleanup(self.end, process)
        return process

    def end(self, process):
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        process.stdout.close()

    def run_script(self, *args):
        process = self.start(*args)
        try:
            said, _ = process.communicate(timeout=60)
        except subprocess.TimeoutExpired:
            self.fail("still running after a minute")
        return process.returncode, said

    def log(self, name):
        path = self.dir / f"{name}.log"
        return path.read_text().splitlines() if path.exists() else []

    def assert_stops_at_once(self, answer, *args):
        self.answers(answer)
        status, said = self.run_script(*args)
        self.assertEqual(status, 77, said)
        self.assertIn("gh auth login -h github.com", said)
        # What GitHub said is shown too.
        self.assertIn(answer.split(" ", 1)[1], said)
        self.assertEqual(len(self.log("gh")), 1, "GitHub is asked once and no more")
        self.assertEqual(self.log("sleep"), [])
        self.assertFalse([line for line in self.log("tart") if line.startswith("clone")])

    def test_stops_when_github_rejects_the_token(self):
        self.assert_stops_at_once(f"1 {BAD_CREDENTIALS}")

    def test_stops_when_a_rejected_token_only_gets_the_anonymous_limit(self):
        self.assert_stops_at_once(f"1 {ANONYMOUS_LIMIT}")

    def test_stops_when_gh_has_no_login(self):
        self.assert_stops_at_once("4 To get started with GitHub CLI, please run:  gh auth login")

    def test_a_single_job_says_so_too(self):
        self.assert_stops_at_once(f"1 {BAD_CREDENTIALS}", "--once")

    def test_waits_longer_after_each_failure(self):
        self.answers(*[f"1 {BAD_GATEWAY}"] * 8)
        status, said = self.run_script()
        self.assertEqual(status, 77, said)
        self.assertEqual(
            self.log("sleep"), ["10", "20", "40", "80", "160", "320", "600", "600"]
        )
        # No runner was registered, so there is none to look for.
        self.assertFalse([line for line in self.log("gh") if "per_page" in line])

    def test_tries_again_when_a_login_that_works_is_over_its_own_limit(self):
        self.answers(f"1 {OWN_LIMIT}")
        self.run_script()
        self.assertEqual(self.log("sleep"), ["10"])

    def test_a_job_that_ran_starts_the_waits_over(self):
        self.answers(f"1 {BAD_GATEWAY}", f"1 {BAD_GATEWAY}", "ok", f"1 {BAD_GATEWAY}")
        status, said = self.run_script()
        self.assertEqual(status, 77, said)
        self.assertIn("Job complete", said)
        self.assertEqual(self.log("sleep"), ["10", "20", "10"])
        # The one runner that was registered is still looked for afterwards.
        self.assertEqual(len([line for line in self.log("gh") if "per_page" in line]), 1)

    def test_ctrl_c_ends_a_wait(self):
        (self.dir / "really-sleep").touch()
        self.answers(f"1 {BAD_GATEWAY}")
        process = self.start()
        said = ""
        while not re.search(r"retrying in \d+s", said):
            line = process.stdout.readline()
            self.assertTrue(line, f"it ended early, saying: {said}")
            said += line
        time.sleep(0.5)
        os.killpg(process.pid, signal.SIGINT)
        rest, _ = process.communicate(timeout=5)
        self.assertNotEqual(process.returncode, 0)
        self.assertNotIn("unbound variable", rest)
        self.assertEqual(len(self.log("gh")), 1)

    def test_rejects_invalid_hc_version_on_provision_without_blocking_cleanup(self):
        tools = self.dir / "bin"
        curl = tools / "curl"
        curl.write_text("#!/bin/sh\nexit 1\n")
        curl.chmod(0o755)
        for bad in ["0.1.22 draft", "0.1.22\ndraft", "0.1.x"]:
            env = dict(self.env, TEMPEST_RUNNER_HC_VERSION=bad)
            prov = subprocess.run(
                [str(SCRIPT), "provision-base"],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(prov.returncode, 2, f"{bad!r}: {prov.stdout}{prov.stderr}")
            self.assertIn("invalid TEMPEST_RUNNER_HC_VERSION", prov.stderr)

            clean = subprocess.run(
                [str(SCRIPT), "cleanup"],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(clean.returncode, 0, f"{bad!r}: {clean.stdout}{clean.stderr}")
        self.assertFalse([line for line in self.log("tart") if line.startswith("run")])

    def test_provision_base_installs_and_verifies_jj(self):
        tools = self.dir / "bin"
        (tools / "curl").write_text("#!/bin/sh\necho '{}'\n")
        (tools / "curl").chmod(0o755)
        (tools / "jq").write_text(
            "#!/bin/sh\necho 'https://example.test/actions-runner-osx-arm64-2.323.0.tar.gz'\n"
        )
        (tools / "jq").chmod(0o755)
        (tools / "ssh").write_text(
            "#!/bin/sh\n"
            'case " $* " in\n'
            '  *" bash -euo pipefail -s "*)\n'
            '    printf "%s\\n" "$@" > "$FAKE/ssh.args"\n'
            '    cat > "$FAKE/provision-remote.sh"\n'
            "    ;;\n"
            "esac\n"
        )
        (tools / "ssh").chmod(0o755)

        prov = subprocess.run(
            [str(SCRIPT), "provision-base"],
            env=self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(prov.returncode, 0, f"{prov.stdout}{prov.stderr}")
        remote_script = self.dir / "provision-remote.sh"
        self.assertTrue(remote_script.is_file())
        ssh_args = (self.dir / "ssh.args").read_text().splitlines()
        bash_idx = ssh_args.index("bash -euo pipefail -s")
        script_args = ssh_args[bash_idx + 1 :]
        self.assertEqual(len(script_args), 4, ssh_args)

        def run_remote(jj_body: str):
            guest_home = Path(tempfile.mkdtemp(dir=self.dir))
            local_bin = guest_home / ".local" / "bin"
            local_bin.mkdir(parents=True)
            brew_log = guest_home / "brew.log"
            for name, body in {
                "brew": (
                    f'echo "$*" >> "{brew_log}"\n'
                    'if [ "$1" = list ]; then exit 1; fi\n'
                    "exit 0\n"
                ),
                "git": "echo 'git version 2.54.0'\n",
                "jj": jj_body,
                "rustup": "exit 0\n",
                "rustc": "echo 'rustc 1.100.1'\n",
                "sccache": "echo 'sccache 0.10.0'\n",
                "hc": f"echo 'hc {script_args[3]}'\n",
                "sw_vers": "echo macOS\n",
                "curl": 'out=""; while [ $# -gt 0 ]; do if [ "$1" = -o ]; then out="$2"; shift 2; else shift; fi; done; [ -n "$out" ] && : > "$out"\n',
                "tar": (
                    "cat > ./config.sh <<'CFG'\n"
                    "#!/bin/sh\n"
                    "echo 2.323.0\n"
                    "CFG\n"
                    "chmod 755 ./config.sh\n"
                ),
            }.items():
                path = local_bin / name
                path.write_text("#!/bin/sh\n" + body)
                path.chmod(0o755)
            env = {
                "HOME": str(guest_home),
                "PATH": f"{local_bin}:/usr/bin:/bin",
                "TMPDIR": str(guest_home),
            }
            res = subprocess.run(
                ["bash", "-euo", "pipefail", str(remote_script), *script_args],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            return res, brew_log.read_text().splitlines() if brew_log.exists() else []

        ok, brew_calls = run_remote("echo 'jj 0.48.0'\n")
        self.assertEqual(ok.returncode, 0, f"{ok.stdout}{ok.stderr}")
        self.assertIn("install jj", brew_calls)
        self.assertIn("jj 0.48.0", ok.stdout)

        crlf, _ = run_remote("printf 'jj 0.48.0\\r\\n'\n")
        self.assertEqual(crlf.returncode, 0, f"{crlf.stdout}{crlf.stderr}")
        self.assertIn("jj 0.48.0", crlf.stdout)

        prerelease, _ = run_remote("echo 'jj 0.48.0-rc.1'\n")
        self.assertEqual(prerelease.returncode, 0, f"{prerelease.stdout}{prerelease.stderr}")
        self.assertIn("jj 0.48.0-rc.1", prerelease.stdout)

        failing, _ = run_remote("exit 1\n")
        self.assertNotEqual(failing.returncode, 0, f"{failing.stdout}{failing.stderr}")
        self.assertIn("error: jj on PATH", failing.stderr)

        for bad_output in ["jj version unavailable", "jj 0.48.0+", "jj 0.48.0-"]:
            non_version, _ = run_remote(f"echo '{bad_output}'\n")
            self.assertNotEqual(
                non_version.returncode,
                0,
                f"{bad_output!r}: {non_version.stdout}{non_version.stderr}",
            )
            self.assertIn("error: jj on PATH", non_version.stderr, bad_output)


if __name__ == "__main__":
    unittest.main()
