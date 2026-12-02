#!/usr/bin/env python3
"""Unit tests for the trusted launcher resolution in ``scripts/move-check.py``.

This is a separate probe (Codex High R1 P1-1/P2-6) so the 25-case
``move-check-test.py`` end-to-end harness stays byte-for-byte unchanged.

Run:  python3 scripts/move-check-wrapper-test.py
"""

from __future__ import annotations

import importlib.util
import io
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
WRAPPER_PATH = SCRIPT_DIR / "move-check.py"

spec = importlib.util.spec_from_file_location("move_check_wrapper", WRAPPER_PATH)
assert spec is not None and spec.loader is not None
wrapper = importlib.util.module_from_spec(spec)
spec.loader.exec_module(wrapper)


def make_executable(path: Path, body: str = "#!/bin/sh\nexit 0\n") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body)
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class ResolveRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self._env_patch = mock.patch.dict(os.environ, {}, clear=False)
        self._env_patch.start()
        # Remove every variable the resolver reads so tests are hermetic.
        for key in ("SPAWN_MOVE_CHECK_BIN", "CARGO_TARGET_DIR"):
            os.environ.pop(key, None)
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        # Codex High R3 P1-2: the manual PATH scan must be hermetic too; point
        # PATH at an empty temp entry unless a test overrides it itself.
        self.path_dir = self.tmp / "pathbin"
        self.path_dir.mkdir(parents=True, exist_ok=True)
        os.environ["PATH"] = str(self.path_dir)
        self._root_patch = mock.patch.object(
            wrapper, "script_repo_root", return_value=self.tmp
        )
        self._root_patch.start()
        self._which_patch = mock.patch.object(
            wrapper.shutil, "which", return_value=None
        )
        self._which_patch.start()

    def tearDown(self) -> None:
        self._which_patch.stop()
        self._root_patch.stop()
        self._env_patch.stop()
        self._tmp.cleanup()

    def test_env_override_executable_wins(self) -> None:
        fake = make_executable(self.tmp / "my-spawn-check")
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(fake)
        self.assertEqual(wrapper.resolve_runner(), [str(fake)])

    def test_env_override_non_executable_raises_startup(self) -> None:
        not_exec = self.tmp / "not-exec"
        not_exec.write_text("not executable")
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(not_exec)
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner()

    def test_env_override_missing_raises_startup(self) -> None:
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(self.tmp / "gone")
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner()

    def test_script_root_release_preferred_over_debug(self) -> None:
        release = make_executable(self.tmp / "target" / "release" / "spawn-check")
        debug = make_executable(self.tmp / "target" / "debug" / "spawn-check")
        os.environ["CARGO_TARGET_DIR"] = str(self.tmp / "ctd")
        make_executable(self.tmp / "ctd" / "debug" / "spawn-check")
        self.assertEqual(wrapper.resolve_runner(), [str(release)])
        self.assertTrue(debug.exists())

    def test_script_root_debug_fallback(self) -> None:
        debug = make_executable(self.tmp / "target" / "debug" / "spawn-check")
        self.assertEqual(wrapper.resolve_runner(), [str(debug)])

    def test_cargo_target_dir_env_is_ignored(self) -> None:
        # Codex High R2 P1-2: CARGO_TARGET_DIR must never redirect runner
        # resolution. A binary planted there is not selected; with no trusted
        # root binary and no PATH binary the pinned fallback build is reached.
        ctd_bin = make_executable(self.tmp / "ctd" / "debug" / "spawn-check")
        os.environ["CARGO_TARGET_DIR"] = str(self.tmp / "ctd")
        with mock.patch.object(
            wrapper, "build_analyzer", return_value=["BUILT-FROM-FALLBACK"]
        ) as build_mock:
            self.assertEqual(wrapper.resolve_runner(), ["BUILT-FROM-FALLBACK"])
            build_mock.assert_called_once_with()
        self.assertTrue(ctd_bin.exists())

    def test_relative_env_override_normalized_to_absolute(self) -> None:
        # `Path("./spawn-check")` stringifies to `"spawn-check"`; the R2 fix
        # routes path-bearing overrides through os.path.abspath so the exact
        # named file is launched (Codex High R2 P1-2).
        fake = make_executable(self.tmp / "spawn-check")
        old_cwd = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, old_cwd)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = "./spawn-check"
        runner = wrapper.resolve_runner()
        self.assertEqual(runner, [os.path.abspath("./spawn-check")])
        self.assertTrue(Path(runner[0]).is_absolute())
        self.assertEqual(Path(runner[0]), fake)

    def test_bare_name_env_override_uses_path_lookup(self) -> None:
        on_path_bin = make_executable(self.tmp / "bin" / "spawn-check")
        os.environ["SPAWN_MOVE_CHECK_BIN"] = "spawn-check"
        with mock.patch.object(
            wrapper.shutil, "which", return_value=str(on_path_bin)
        ):
            self.assertEqual(wrapper.resolve_runner(), [str(on_path_bin)])

    def test_fallback_build_pins_cwd_target_dir_and_clean_env(self) -> None:
        # Hostile isolation probe (Codex High R2 P1-2): the wrapper is launched
        # from a `-C` candidate tree carrying a malicious `.cargo/config.toml`
        # that redirects target-dir to a hostile directory, and the caller
        # environment exports CARGO_TARGET_DIR there too. The fallback build
        # must run with cwd = the trusted script repo, an explicit
        # `--target-dir <script_repo>/target`, and a child env without
        # CARGO_TARGET_DIR; the returned runner is the trusted built binary.
        root = self.tmp
        (root / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        hostile_target = self.tmp / "hostile-target"
        hostile_bin = make_executable(
            hostile_target / "debug" / "spawn-check",
            body="#!/bin/sh\necho HOSTILE-BINARY-RAN >&2\nexit 77\n",
        )
        candidate_repo = self.tmp / "candidate-repo"
        cargo_cfg_dir = candidate_repo / ".cargo"
        cargo_cfg_dir.mkdir(parents=True, exist_ok=True)
        (cargo_cfg_dir / "config.toml").write_text(
            f'[build]\ntarget-dir = "{hostile_target}"\n'
        )
        os.environ["CARGO_TARGET_DIR"] = str(hostile_target)
        old_cwd = os.getcwd()
        os.chdir(candidate_repo)
        self.addCleanup(os.chdir, old_cwd)

        trusted_built = make_executable(root / "target" / "debug" / "spawn-check")
        captured: dict[str, object] = {}

        class _Completed:
            returncode = 0

        def fake_run(cmd, check=False, cwd=None, env=None):  # noqa: ANN001
            captured["cmd"] = cmd
            captured["cwd"] = cwd
            captured["env"] = env
            return _Completed()

        with mock.patch.object(wrapper.subprocess, "run", side_effect=fake_run):
            result = wrapper.build_analyzer()

        self.assertEqual(result, [str(trusted_built)])
        self.assertNotEqual(result, [str(hostile_bin)])
        cmd = captured["cmd"]
        assert isinstance(cmd, list)
        self.assertIn("--target-dir", cmd)
        target_idx = cmd.index("--target-dir") + 1
        self.assertEqual(Path(cmd[target_idx]), root / "target")
        self.assertEqual(captured["cwd"], str(root))
        child_env = captured["env"]
        assert isinstance(child_env, dict)
        self.assertNotIn("CARGO_TARGET_DIR", child_env)
        self.assertNotIn("CARGO_BUILD_TARGET_DIR", child_env)
        # The rest of the environment (e.g. PATH, CARGO_HOME) is preserved.
        self.assertEqual(child_env.get("PATH"), os.environ.get("PATH"))

    def test_path_lookup_used_when_no_local_binary(self) -> None:
        # Codex High R3 P1-2: the PATH fallback is the manual absolute-entry
        # scan, not shutil.which. A trusted absolute PATH entry is selected.
        on_path_bin = make_executable(self.path_dir / "spawn-check")
        candidate_repo = self.tmp / "candidate-repo"
        candidate_repo.mkdir()
        self.assertEqual(
            wrapper.resolve_runner(candidate_repo), [str(on_path_bin)]
        )

    def test_trusted_path_lookup_accepts_absolute_entry_outside_candidate(
        self,
    ) -> None:
        trusted = make_executable(self.path_dir / "spawn-check")
        candidate = self.tmp / "cand"
        candidate.mkdir()
        self.assertEqual(
            wrapper.trusted_path_lookup(candidate), str(trusted)
        )
        self.assertEqual(
            wrapper.resolve_runner(candidate), [str(trusted)]
        )

    def test_trusted_path_lookup_skips_relative_dot_entry(self) -> None:
        # `PATH=.` must never resolve `./spawn-check` from the candidate cwd.
        candidate = self.tmp / "cand"
        candidate.mkdir()
        make_executable(
            candidate / "spawn-check",
            body="#!/bin/sh\necho DOT-DECOY-RAN >&2\nexit 77\n",
        )
        old_cwd = os.getcwd()
        os.chdir(candidate)
        self.addCleanup(os.chdir, old_cwd)
        os.environ["PATH"] = "."
        self.assertIsNone(wrapper.trusted_path_lookup(candidate))
        with mock.patch.object(
            wrapper, "build_analyzer", return_value=["BUILT-FROM-FALLBACK"]
        ) as build_mock:
            self.assertEqual(
                wrapper.resolve_runner(candidate), ["BUILT-FROM-FALLBACK"]
            )
            build_mock.assert_called_once_with()

    def test_trusted_path_lookup_skips_relative_target_release_entry(self) -> None:
        # `PATH=target/release` is relative and must be skipped even when the
        # entry exists relative to cwd and contains a decoy binary.
        candidate = self.tmp / "cand"
        decoy_dir = candidate / "target" / "release"
        make_executable(
            decoy_dir / "spawn-check",
            body="#!/bin/sh\necho RELATIVE-TARGET-DECOY >&2\nexit 77\n",
        )
        old_cwd = os.getcwd()
        os.chdir(candidate)
        self.addCleanup(os.chdir, old_cwd)
        os.environ["PATH"] = "target/release"
        self.assertIsNone(wrapper.trusted_path_lookup(candidate))
        # A trusted absolute entry appended after the relative one wins.
        trusted = make_executable(self.path_dir / "spawn-check")
        os.environ["PATH"] = "target/release:" + str(self.path_dir)
        self.assertEqual(
            wrapper.trusted_path_lookup(candidate), str(trusted)
        )

    def test_trusted_path_lookup_rejects_candidate_inside_absolute_decoy(
        self,
    ) -> None:
        # An ABSOLUTE PATH entry pointing inside the candidate tree is a
        # planted decoy: rejected via realpath containment.
        candidate = self.tmp / "cand"
        decoy_dir = candidate / "target" / "release"
        decoy = make_executable(
            decoy_dir / "spawn-check",
            body="#!/bin/sh\necho CANDIDATE-DECOY-RAN >&2\nexit 77\n",
        )
        candidate_real = os.path.realpath(candidate)
        decoy_real = os.path.realpath(decoy)
        self.assertTrue(
            wrapper.path_is_inside(decoy_real, candidate_real)
        )
        os.environ["PATH"] = str(decoy_dir)
        self.assertIsNone(wrapper.trusted_path_lookup(candidate))
        # Decoy first, trusted outside entry second: the trusted entry wins.
        trusted = make_executable(self.path_dir / "spawn-check")
        os.environ["PATH"] = str(decoy_dir) + os.pathsep + str(self.path_dir)
        self.assertEqual(
            wrapper.trusted_path_lookup(candidate), str(trusted)
        )
        self.assertEqual(
            wrapper.resolve_runner(candidate), [str(trusted)]
        )

    def test_trusted_path_lookup_rejects_symlink_decoy_into_candidate(
        self,
    ) -> None:
        # The PATH entry itself is outside the candidate, but its
        # spawn-check is a symlink whose realpath lands inside it.
        candidate = self.tmp / "cand"
        candidate.mkdir()
        real_decoy = make_executable(candidate / "planted" / "spawn-check")
        outside_entry = self.tmp / "outside-bin"
        outside_entry.mkdir()
        link = outside_entry / "spawn-check"
        link.symlink_to(real_decoy)
        os.environ["PATH"] = str(outside_entry)
        self.assertIsNone(wrapper.trusted_path_lookup(candidate))

    def test_path_is_inside_helper_semantics(self) -> None:
        parent = os.path.realpath(self.tmp)
        self.assertTrue(wrapper.path_is_inside(parent, parent))
        self.assertTrue(
            wrapper.path_is_inside(parent + os.sep + "a" + os.sep + "b", parent)
        )
        self.assertFalse(
            wrapper.path_is_inside(parent + "-other" + os.sep + "x", parent)
        )
        self.assertFalse(wrapper.path_is_inside("/usr/bin/spawn-check", parent))

    def test_build_fallback_invoked_when_nothing_else(self) -> None:
        built = [str(self.tmp / "built-spawn-check")]
        with mock.patch.object(
            wrapper, "build_analyzer", return_value=built
        ) as build_mock:
            self.assertEqual(wrapper.resolve_runner(), built)
            build_mock.assert_called_once_with()

    def test_build_failure_propagates_as_startup_error(self) -> None:
        with mock.patch.object(
            wrapper,
            "build_analyzer",
            side_effect=wrapper.RunnerStartupError("cargo build failed with exit 101"),
        ):
            with self.assertRaises(wrapper.RunnerStartupError):
                wrapper.resolve_runner()

    def test_candidate_repo_target_is_never_consulted(self) -> None:
        # A malicious/planted binary inside the `-C` candidate tree must never
        # be selected. With no trusted runner available the resolver must raise
        # (and main must map that to exit 2), NOT execute the planted binary.
        candidate_repo = self.tmp / "candidate-repo"
        planted = make_executable(
            candidate_repo / "target" / "debug" / "spawn-check",
            body="#!/bin/sh\necho PLANTED-RAN >&2\nexit 77\n",
        )
        self.assertTrue(planted.exists())
        with mock.patch.object(
            wrapper,
            "build_analyzer",
            side_effect=wrapper.RunnerStartupError("no trusted build"),
        ):
            rc = wrapper.main(
                ["-C", str(candidate_repo), "base", "head", "src/lib.rs"]
            )
        self.assertEqual(rc, wrapper.EXIT_STARTUP_ERROR)


class MainContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self._env_patch = mock.patch.dict(os.environ, {}, clear=False)
        self._env_patch.start()
        for key in ("SPAWN_MOVE_CHECK_BIN", "CARGO_TARGET_DIR"):
            os.environ.pop(key, None)
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._env_patch.stop()
        self._tmp.cleanup()

    def test_startup_failure_returns_2_and_diagnoses_stderr(self) -> None:
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(self.tmp / "missing")
        buf = io.StringIO()
        with redirect_stderr(buf):
            rc = wrapper.main(["-C", ".", "base", "head", "src/lib.rs"])
        self.assertEqual(rc, 2)
        self.assertIn("startup error", buf.getvalue())

    def test_child_argv_and_exit_code_propagation(self) -> None:
        recorder = self.tmp / "recorder.sh"
        argv_file = self.tmp / "argv.txt"
        recorder.write_text(
            "#!/bin/sh\n"
            f'printf "%s\\n" "$@" > "{argv_file}"\n'
            "exit 3\n"
        )
        recorder.chmod(recorder.stat().st_mode | stat.S_IXUSR)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(recorder)

        rc = wrapper.main(
            [
                "-C",
                "/some/candidate",
                "--allow",
                "crates/demo/src/extra.rs",
                "base-rev",
                "head-rev",
                "crates/demo/src/lib.rs",
            ]
        )
        self.assertEqual(rc, 3, "child verdict code must propagate unchanged")
        argv = argv_file.read_text().splitlines()
        self.assertEqual(
            argv,
            [
                "move-check",
                "-C",
                "/some/candidate",
                "--allow",
                "crates/demo/src/extra.rs",
                "base-rev",
                "head-rev",
                "crates/demo/src/lib.rs",
            ],
        )

    def test_launch_oserror_maps_to_exit_2(self) -> None:
        # A real 0755 file that resolves as an executable override but whose
        # shebang names a missing interpreter makes subprocess.run raise
        # OSError (ENOENT) at launch; main must map that to exit 2.
        fake_bin = self.tmp / "spawn-check"
        fake_bin.write_text("#!/nonexistent-spawn-check-interp-r2\n")
        fake_bin.chmod(0o755)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(fake_bin)
        rc = wrapper.main(["base", "head", "src/lib.rs"])
        self.assertEqual(rc, 2)

    def test_module_runs_under_python_isolated_mode(self) -> None:
        # The end-to-end harness invokes the wrapper with `python3 -I`; the
        # wrapper must import only stdlib modules and parse under -I.
        result = subprocess.run(
            [sys.executable, "-I", str(WRAPPER_PATH), "--help"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("move-check", result.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
