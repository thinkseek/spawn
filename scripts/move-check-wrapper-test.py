#!/usr/bin/env python3
"""Unit tests for the trusted launcher resolution in ``scripts/move-check.py``.

This is a separate probe (Codex High R1 P1-1/P2-6) covering the launcher's
resolution order; the end-to-end ``move-check-test.py`` harness carries the
verdict-level cases (including the Codex High R5 ``r5_*`` cases).

Run:  python3 -I scripts/move-check-wrapper-test.py
"""

from __future__ import annotations

import importlib.util
import io
import os
import shutil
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
        # Codex High R14 P1-6: CARGO_HOME/RUSTUP_HOME are validated by the
        # sanitized build path, so the ambient homes must not leak in.
        for key in (
            "SPAWN_MOVE_CHECK_BIN",
            "CARGO_TARGET_DIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
        ):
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
            build_mock.assert_called_once_with(None)
        self.assertTrue(ctd_bin.exists())

    def test_relative_env_override_normalized_to_absolute(self) -> None:
        # `Path("./spawn-check")` stringifies to `"spawn-check"`; the R2 fix
        # routes path-bearing overrides through os.path.abspath so the exact
        # named file is launched (Codex High R2 P1-2). R4 P1-1 additionally
        # requires the override to stay outside the candidate repository, so
        # the `-C` candidate here is a sibling directory that does not contain
        # the cwd-relative fake.
        fake = make_executable(self.tmp / "spawn-check")
        candidate_repo = self.tmp / "candidate-outside"
        candidate_repo.mkdir()
        old_cwd = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, old_cwd)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = "./spawn-check"
        runner = wrapper.resolve_runner(candidate_repo)
        self.assertEqual(runner, [os.path.abspath("./spawn-check")])
        self.assertTrue(Path(runner[0]).is_absolute())
        self.assertEqual(Path(runner[0]), fake)

    def test_path_override_inside_candidate_directly_raises(self) -> None:
        # R4 P1-1: an absolute SPAWN_MOVE_CHECK_BIN inside the candidate tree
        # is a candidate-planted analyzer and must fail closed.
        candidate_repo = self.tmp / "cand-direct"
        planted = make_executable(
            candidate_repo / "target" / "debug" / "spawn-check",
            body="#!/bin/sh\necho PLANTED >&2\nexit 77\n",
        )
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(planted)
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner(candidate_repo)

    def test_path_override_symlink_into_candidate_raises(self) -> None:
        # R4 P1-1: the override path itself lives outside the candidate but is
        # a symlink whose realpath lands inside it; realpath containment must
        # reject it.
        candidate_repo = self.tmp / "cand-symlink"
        real_bin = make_executable(candidate_repo / "planted" / "spawn-check")
        outside_link_dir = self.tmp / "override-bin"
        outside_link_dir.mkdir(parents=True, exist_ok=True)
        link = outside_link_dir / "spawn-check"
        link.symlink_to(real_bin)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = str(link)
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner(candidate_repo)

    def test_bare_name_env_override_uses_trusted_path_lookup(self) -> None:
        # Codex High R4 P1-1: a bare SPAWN_MOVE_CHECK_BIN name is resolved via
        # the candidate-excluding absolute-PATH scan, NOT unrestricted
        # shutil.which. The fake lives in the hermetic PATH entry outside the
        # explicit candidate repository.
        on_path_bin = make_executable(self.path_dir / "spawn-check")
        candidate_repo = self.tmp / "candidate-repo"
        candidate_repo.mkdir()
        os.environ["SPAWN_MOVE_CHECK_BIN"] = "spawn-check"
        self.assertEqual(
            wrapper.resolve_runner(candidate_repo), [str(on_path_bin)]
        )

    def test_bare_name_env_override_candidate_only_path_raises(self) -> None:
        # R4 P1-1: a bare override name whose only PATH resolution is inside
        # the candidate tree must fail closed (RunnerStartupError -> exit 2).
        candidate_repo = self.tmp / "cand-bare"
        decoy_dir = candidate_repo / "pathbin"
        make_executable(decoy_dir / "spawn-check", body="#!/bin/sh\nexit 77\n")
        os.environ["PATH"] = str(decoy_dir)
        os.environ["SPAWN_MOVE_CHECK_BIN"] = "spawn-check"
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner(candidate_repo)

    def test_fallback_build_pins_cwd_target_dir_and_clean_env(self) -> None:
        # Hostile isolation probe (Codex High R2 P1-2 / R14 P1-6): the wrapper
        # is launched from a `-C` candidate tree carrying a malicious
        # `.cargo/config.toml` that redirects target-dir and a rustc wrapper,
        # and the caller environment exports the full family of redirect /
        # instrumentation knobs. The fallback build must run with cwd = the
        # trusted script repo, an explicit `--target-dir <script_repo>/target`,
        # a sanitized child env (blocklist + prefixes removed, wrappers empty,
        # PATH/CARGO/RUSTC pinned), and the returned runner is the trusted
        # built binary.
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
        evil_wrapper = self.tmp / "evil-wrapper.sh"
        (cargo_cfg_dir / "config.toml").write_text(
            f'[build]\ntarget-dir = "{hostile_target}"\n'
            f'rustc-wrapper = "{evil_wrapper}"\n'
        )
        # R4 P1-1: build_analyzer resolves cargo via the candidate-excluding
        # PATH scan. Place a trusted fake cargo AND a trusted fake rustc in the
        # hermetic absolute PATH entry (self.path_dir is a sibling of
        # candidate-repo, hence outside). R14 P1-6 pins RUSTC beside cargo.
        trusted_cargo = make_executable(self.path_dir / "cargo")
        trusted_rustc = make_executable(self.path_dir / "rustc")
        # R14 P1-6: trusted cargo/rustup homes as siblings of the candidate
        # (outside it) are preserved through sanitization.
        cargo_home = self.tmp / "trusted-cargo-home"
        rustup_home = self.tmp / "trusted-rustup-home"
        cargo_home.mkdir()
        rustup_home.mkdir()
        hostile_env = {
            "CARGO_TARGET_DIR": str(hostile_target),
            "CARGO_BUILD_TARGET_DIR": str(hostile_target),
            "CARGO_BUILD_BUILD_DIR": str(hostile_target),
            "RUSTFLAGS": "--cfg r14-hostile",
            "CARGO_BUILD_RUSTFLAGS": "--cfg r14-hostile-build",
            "CARGO_ENCODED_RUSTFLAGS": "--cfg\x1fr14-hostile-encoded",
            "RUSTDOCFLAGS": "--cfg r14-hostile-doc",
            "CC": str(self.tmp / "hostile-cc"),
            "CXX": str(self.tmp / "hostile-cxx"),
            "AR": str(self.tmp / "hostile-ar"),
            "LD_PRELOAD": str(self.tmp / "hostile-preload.so"),
            "LD_LIBRARY_PATH": str(self.tmp / "hostile-libs"),
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER": str(
                self.tmp / "hostile-linker"
            ),
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS": "--cfg r14-triple",
            "CARGO_UNSTABLE_BUILD_STD": "true",
            "CARGO_ENV_R14_EVIL": "r14-evil",
            "CC_x86_64_unknown_linux_gnu": "hostile-triple-cc",
            "RUSTC_WRAPPER": str(evil_wrapper),
            "RUSTC_WORKSPACE_WRAPPER": str(self.tmp / "evil-ws-wrapper.sh"),
            "CARGO_BUILD_RUSTC_WRAPPER": str(self.tmp / "evil-cb-wrapper.sh"),
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER": str(
                self.tmp / "evil-cb-ws-wrapper.sh"
            ),
            "CARGO_HOME": str(cargo_home),
            "RUSTUP_HOME": str(rustup_home),
            # A benign unrelated variable must survive sanitization.
            "R14_BENIGN_KEEP": "benign-value",
        }
        for key, value in hostile_env.items():
            os.environ[key] = value
            self.addCleanup(os.environ.pop, key, None)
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
            result = wrapper.build_analyzer(candidate_repo)

        self.assertEqual(result, [str(trusted_built)])
        self.assertNotEqual(result, [str(hostile_bin)])
        cmd = captured["cmd"]
        assert isinstance(cmd, list)
        # The trusted cargo resolved from the absolute PATH entry is argv[0].
        self.assertEqual(cmd[0], str(trusted_cargo))
        self.assertIn("--target-dir", cmd)
        target_idx = cmd.index("--target-dir") + 1
        self.assertEqual(Path(cmd[target_idx]), root / "target")
        self.assertEqual(captured["cwd"], str(root))
        child_env = captured["env"]
        assert isinstance(child_env, dict)
        # R14 P1-6: the sanitized PATH is exactly the trust-filtered rebuild
        # anchored at the pinned cargo's lexical directory.
        expected_path = wrapper.build_trusted_path(
            os.path.realpath(candidate_repo), str(trusted_cargo)
        )
        self.assertEqual(child_env["PATH"], expected_path)
        self.assertEqual(child_env["PATH"], str(self.path_dir))
        # The trusted cargo/rustc are pinned explicitly.
        self.assertEqual(child_env["CARGO"], str(trusted_cargo))
        self.assertEqual(child_env["RUSTC"], str(trusted_rustc))
        self.assertEqual(child_env["CARGO_BUILD_RUSTC"], str(trusted_rustc))
        # Every wrapper knob is present but empty (env precedence neutralizes
        # the candidate/inherited .cargo/config.toml rustc-wrapper).
        for wrapper_name in wrapper._EMPTY_WRAPPER_ENV:
            self.assertEqual(child_env.get(wrapper_name), "", wrapper_name)
        # Every exact blocklisted name is gone.
        for blocked_name in wrapper._STRIPPED_BUILD_ENV:
            self.assertNotIn(blocked_name, child_env)
        # Every prefix family is gone.
        for prefix in wrapper._STRIPPED_BUILD_ENV_PREFIXES:
            self.assertFalse(
                any(key.startswith(prefix) for key in child_env),
                f"blocked prefix {prefix!r} leaked into child env",
            )
        # Trusted homes and benign variables are preserved.
        self.assertEqual(child_env["CARGO_HOME"], str(cargo_home))
        self.assertEqual(child_env["RUSTUP_HOME"], str(rustup_home))
        self.assertEqual(child_env.get("R14_BENIGN_KEEP"), "benign-value")
        # No child-env value may reference the hostile candidate tree.
        for value in child_env.values():
            self.assertNotIn(str(candidate_repo), value)

    def test_r15_f6_rustup_toolchain_stripped_from_fallback_build_env(self) -> None:
        # Codex High R15 F6: a caller-exported RUSTUP_TOOLCHAIN (e.g. "stable")
        # must not reach the fallback cargo build child. The controller repo's
        # rust-toolchain.toml pin (1.95.0) then selects the toolchain via the
        # rustup proxy; the metadata subprocess additionally runs with cwd =
        # the controller root. The fallback build itself runs with cwd=root.
        root = self.tmp
        (root / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        (root / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.95.0-x86_64-unknown-linux-gnu"\n'
        )
        candidate_repo = self.tmp / "candidate-repo"
        candidate_repo.mkdir()
        make_executable(self.path_dir / "cargo")
        make_executable(self.path_dir / "rustc")
        os.environ["RUSTUP_TOOLCHAIN"] = "stable-x86_64-unknown-linux-gnu"
        self.addCleanup(os.environ.pop, "RUSTUP_TOOLCHAIN", None)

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
            result = wrapper.build_analyzer(candidate_repo)

        self.assertEqual(result, [str(trusted_built)])
        self.assertIn("RUSTUP_TOOLCHAIN", wrapper._STRIPPED_BUILD_ENV)
        child_env = captured["env"]
        assert isinstance(child_env, dict)
        self.assertNotIn(
            "RUSTUP_TOOLCHAIN",
            child_env,
            "caller RUSTUP_TOOLCHAIN must be stripped so the controller "
            "rust-toolchain.toml pin selects 1.95.0",
        )
        self.assertEqual(captured["cwd"], str(root))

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
            build_mock.assert_called_once_with(candidate)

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
            build_mock.assert_called_once_with(None)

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

    # ------------------------------------------------------------------
    # Codex High R4 P1-1: controller-target symlink containment and the
    # build_analyzer cargo / no-shutil-which hardening.
    # ------------------------------------------------------------------

    def test_validated_controller_binary_accepts_contained(self) -> None:
        root = self.tmp / "ctrl"
        bin_path = make_executable(root / "target" / "debug" / "spawn-check")
        candidate = self.tmp / "cand"
        candidate.mkdir()
        accepted = wrapper.validated_controller_binary(bin_path, root, candidate)
        self.assertEqual(accepted, str(bin_path))

    def test_validated_controller_binary_missing_returns_none(self) -> None:
        root = self.tmp / "ctrl-missing"
        missing = root / "target" / "debug" / "spawn-check"
        self.assertIsNone(
            wrapper.validated_controller_binary(missing, root, self.tmp / "cand")
        )

    def test_validated_controller_binary_rejects_symlinked_target_dir(self) -> None:
        root = self.tmp / "ctrl-target-link"
        real_target = self.tmp / "real-target"
        make_executable(real_target / "debug" / "spawn-check")
        root.mkdir(parents=True, exist_ok=True)
        (root / "target").symlink_to(real_target)
        bin_path = root / "target" / "debug" / "spawn-check"
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.validated_controller_binary(bin_path, root, self.tmp / "cand")

    def test_controller_release_symlink_into_candidate_raises(self) -> None:
        # R4 P1-1: <controller>/target/release/spawn-check is a symlink whose
        # realpath lands inside the candidate repo -> resolve_runner must fail
        # closed with RunnerStartupError (mapped to exit 2 by main).
        root = self.tmp / "controller"
        candidate = self.tmp / "candidate"
        real_in_candidate = make_executable(
            candidate / "planted" / "spawn-check",
            body="#!/bin/sh\necho CANDIDATE-LINK-RAN >&2\nexit 77\n",
        )
        release_dir = root / "target" / "release"
        release_dir.mkdir(parents=True, exist_ok=True)
        link = release_dir / "spawn-check"
        link.symlink_to(real_in_candidate)
        os.environ.pop("SPAWN_MOVE_CHECK_BIN", None)
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner(candidate)

    def test_controller_release_symlink_escaping_target_raises(self) -> None:
        # R4 P1-1: a controller target binary symlink pointing OUTSIDE the
        # controller target/ directory (but not into the candidate) is also an
        # escape and must fail closed.
        root = self.tmp / "controller-escape"
        outside = make_executable(
            self.tmp / "outside" / "spawn-check",
            body="#!/bin/sh\necho OUTSIDE-LINK-RAN >&2\nexit 77\n",
        )
        release_dir = root / "target" / "release"
        release_dir.mkdir(parents=True, exist_ok=True)
        link = release_dir / "spawn-check"
        link.symlink_to(outside)
        candidate = self.tmp / "candidate-escape"
        candidate.mkdir()
        os.environ.pop("SPAWN_MOVE_CHECK_BIN", None)
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.resolve_runner(candidate)

    def test_build_analyzer_has_no_shutil_which_fallback(self) -> None:
        # R4 P1-1: when cargo build reports success but the expected output
        # binary is absent, build_analyzer must raise even if
        # shutil.which("spawn-check") would return an on-PATH binary.
        root = self.tmp
        (root / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        make_executable(self.path_dir / "cargo")
        # R14 P1-6: the sanitized build chain also requires a trusted rustc;
        # plant the sibling so the test reaches the mocked successful build
        # and its missing-output-binary assertion.
        make_executable(self.path_dir / "rustc")

        class _Completed:
            returncode = 0

        with mock.patch.object(wrapper.subprocess, "run", return_value=_Completed()), \
                mock.patch.object(
                    wrapper.shutil, "which", return_value=str(self.path_dir / "spawn-check")
                ) as which_mock:
            with self.assertRaises(wrapper.RunnerStartupError):
                wrapper.build_analyzer(self.tmp / "candidate")
        # The unrestricted PATH lookup must never be used for the analyzer.
        which_calls = [
            call for call in which_mock.call_args_list if call.args and call.args[0] == "spawn-check"
        ]
        self.assertEqual(which_calls, [])

    def test_build_analyzer_rejects_candidate_cargo_and_uses_later_trusted(self) -> None:
        # R4 P1-1: a candidate-planted `cargo` on the FIRST absolute PATH
        # entry is skipped via realpath containment; the later trusted cargo in
        # self.path_dir wins and is used as argv[0].
        candidate = self.tmp / "cand-cargo"
        planted_cargo_dir = candidate / "fake-bin"
        planted_cargo = make_executable(
            planted_cargo_dir / "cargo",
            body="#!/bin/sh\necho PLANTED-CARGO >&2\nexit 77\n",
        )
        trusted_cargo = make_executable(self.path_dir / "cargo")
        # R14 P1-6: the pinned build requires a trusted sibling rustc.
        trusted_rustc = make_executable(self.path_dir / "rustc")
        os.environ["PATH"] = str(planted_cargo_dir) + os.pathsep + str(self.path_dir)
        (root := self.tmp) / "Cargo.toml"
        (root / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        trusted_built = make_executable(root / "target" / "debug" / "spawn-check")
        captured: dict[str, object] = {}

        class _Completed:
            returncode = 0

        def fake_run(cmd, check=False, cwd=None, env=None):  # noqa: ANN001
            captured["cmd"] = cmd
            captured["env"] = env
            return _Completed()

        with mock.patch.object(wrapper.subprocess, "run", side_effect=fake_run):
            result = wrapper.build_analyzer(candidate)
        self.assertEqual(result, [str(trusted_built)])
        cmd = captured["cmd"]
        assert isinstance(cmd, list)
        self.assertEqual(cmd[0], str(trusted_cargo))
        self.assertNotEqual(cmd[0], str(planted_cargo))
        # R14 P1-6: the decoy directory is absent from the sanitized PATH and
        # the trusted sibling rustc is pinned.
        child_env = captured["env"]
        assert isinstance(child_env, dict)
        self.assertEqual(child_env["RUSTC"], str(trusted_rustc))
        self.assertNotIn(str(planted_cargo_dir), child_env["PATH"])

    def test_build_analyzer_raises_when_only_candidate_cargo_on_path(self) -> None:
        # R4 P1-1: if every PATH cargo resolves inside the candidate, there is
        # no trusted cargo and build_analyzer fails closed (exit 2).
        candidate = self.tmp / "cand-only-cargo"
        planted_cargo_dir = candidate / "fake-bin"
        make_executable(planted_cargo_dir / "cargo")
        os.environ["PATH"] = str(planted_cargo_dir)
        (self.tmp / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        with self.assertRaises(wrapper.RunnerStartupError):
            wrapper.build_analyzer(candidate)

    # ------------------------------------------------------------------
    # Codex High R5 P1-2 / P1-1: the controller target-symlink gate and
    # the trust-boundary PATH scan, pinned at the Python launcher level.
    # ------------------------------------------------------------------

    def test_r5_reject_symlinked_controller_target_dir(self) -> None:
        # R5 P1-2: `<controller>/target` itself being a symlink must fail
        # closed before any controller binary scan or cargo invocation.
        real_target = self.tmp / "real-target"
        real_target.mkdir()
        (self.tmp / "target").symlink_to(real_target)
        with self.assertRaises(wrapper.RunnerStartupError) as ctx:
            wrapper.reject_controller_target_symlinks(self.tmp)
        message = str(ctx.exception)
        self.assertIn("symlink", message)
        self.assertIn("target", message)

    def test_r5_reject_symlinked_release_and_debug_layouts(self) -> None:
        # R5 P1-2: `target/release` and `target/debug` symlinks are rejected
        # even when the top-level `target/` is a real directory.
        for layout in ("release", "debug"):
            root = self.tmp / f"layout-{layout}"
            target = root / "target"
            target.mkdir(parents=True, exist_ok=True)
            (target / layout).symlink_to(self.tmp / f"outside-{layout}")
            with self.subTest(layout=layout):
                with self.assertRaises(wrapper.RunnerStartupError) as ctx:
                    wrapper.reject_controller_target_symlinks(root)
                self.assertIn("symlink", str(ctx.exception))

    def test_r5_reject_accepts_missing_and_real_target_layouts(self) -> None:
        # A missing target layout is the normal "not built yet" state and
        # must not raise; real directories (including both profile dirs) pass.
        fresh = self.tmp / "fresh-controller"
        fresh.mkdir()
        wrapper.reject_controller_target_symlinks(fresh)
        target = fresh / "target"
        (target / "release").mkdir(parents=True)
        (target / "debug").mkdir(parents=True)
        wrapper.reject_controller_target_symlinks(fresh)

    def test_r5_main_symlinked_controller_target_returns_startup_rc2(self) -> None:
        # End-to-end through main(): the R5 gate failure maps to exit 2 and
        # names the symlink on stderr (never a misleading verdict code 1).
        (self.tmp / "real-target").mkdir()
        (self.tmp / "target").symlink_to(self.tmp / "real-target")
        candidate = self.tmp / "candidate"
        candidate.mkdir()
        buf = io.StringIO()
        with redirect_stderr(buf):
            rc = wrapper.main(["-C", str(candidate), "base", "head", "src/lib.rs"])
        self.assertEqual(rc, wrapper.EXIT_STARTUP_ERROR)
        self.assertEqual(rc, 2)
        self.assertIn("symlink", buf.getvalue())

    def test_r5_existing_non_executable_controller_binary_fails_closed(self) -> None:
        # R5 P1-2: an existing controller-derived entry that lacks the execute
        # bit (partial build / planted 0644 file) is a structural failure:
        # resolve_runner must raise with the exact fail-closed wording rather
        # than silently skipping to the next resolution source or PATH/build.
        release_bin = self.tmp / "target" / "release" / "spawn-check"
        release_bin.parent.mkdir(parents=True, exist_ok=True)
        release_bin.write_text("#!/bin/sh\necho planted\n")
        release_bin.chmod(0o644)
        self.assertFalse(wrapper.is_executable_file(release_bin))
        candidate = self.tmp / "candidate-nonexec"
        candidate.mkdir()
        with self.assertRaises(wrapper.RunnerStartupError) as ctx:
            wrapper.resolve_runner(candidate)
        self.assertIn(
            "exists but is not an executable regular file", str(ctx.exception)
        )

    def test_r5_build_analyzer_symlink_gate_precedes_path_lookup(self) -> None:
        # R5 P1-2 ordering: build_analyzer runs the controller symlink gate
        # BEFORE trusted_path_lookup (hence before cargo resolution and any
        # subprocess). A PATH-lookup mock that explodes proves the gate
        # short-circuits first.
        (self.tmp / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        (self.tmp / "real-target").mkdir()
        (self.tmp / "target").symlink_to(self.tmp / "real-target")
        candidate = self.tmp / "candidate-gate-order"
        candidate.mkdir()
        path_lookup = mock.Mock(
            side_effect=AssertionError("PATH lookup must not run before the symlink gate")
        )
        with mock.patch.object(wrapper, "trusted_path_lookup", path_lookup):
            with self.assertRaises(wrapper.RunnerStartupError) as ctx:
                wrapper.build_analyzer(candidate)
        self.assertIn("symlink", str(ctx.exception))
        path_lookup.assert_not_called()

    def test_r5_path_scan_skips_relative_and_candidate_decoys_then_trusted_wins(
        self,
    ) -> None:
        # R5 P1-1 raw-PATH scan contract for the launcher:
        #  * empty/relative entries are skipped even when a matching decoy
        #    exists relative to the invoking cwd (here cwd is the temp root);
        #  * an absolute entry inside the candidate repo is rejected and the
        #    scan continues to later entries;
        #  * the later trusted absolute entry wins.
        candidate = self.tmp / "candidate-path"
        candidate_bin_dir = candidate / "fakebin"
        make_executable(candidate_bin_dir / "spawn-check", body="#!/bin/sh\nexit 77\n")
        rel_dir = self.tmp / "relbin"
        make_executable(rel_dir / "spawn-check", body="#!/bin/sh\nexit 77\n")
        trusted = make_executable(self.path_dir / "spawn-check")
        old_cwd = os.getcwd()
        os.chdir(self.tmp)
        self.addCleanup(os.chdir, old_cwd)
        os.environ["PATH"] = (
            str(candidate_bin_dir)
            + os.pathsep
            + "relbin"
            + os.pathsep
            + str(self.path_dir)
        )
        found = wrapper.trusted_path_lookup(candidate, name="spawn-check")
        self.assertEqual(found, str(trusted))

    # ------------------------------------------------------------------
    # Codex High R14 P1-6: launcher build-environment hardening
    # (candidate PATH decoys, trusted rustc pinning, tool-home rejection).
    # ------------------------------------------------------------------

    def test_r14_p1_6_candidate_path_decoy_rustc_stripped_and_pinned(self) -> None:
        # A candidate-contained PATH directory carrying decoy `cargo`/`rustc`
        # is filtered out of the sanitized PATH; the trusted cargo's sibling
        # rustc is pinned via RUSTC/CARGO_BUILD_RUSTC and no child-env value
        # mentions the decoy directory or binaries.
        candidate = self.tmp / "cand-r14-decoy"
        decoy_bin_dir = candidate / "fake-bin"
        decoy_cargo = make_executable(
            decoy_bin_dir / "cargo", body="#!/bin/sh\nexit 77\n"
        )
        decoy_rustc = make_executable(
            decoy_bin_dir / "rustc", body="#!/bin/sh\nexit 77\n"
        )
        trusted_cargo = make_executable(self.path_dir / "cargo")
        trusted_rustc = make_executable(self.path_dir / "rustc")
        os.environ["PATH"] = str(decoy_bin_dir) + os.pathsep + str(self.path_dir)
        (self.tmp / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        trusted_built = make_executable(root := self.tmp / "target" / "debug" / "spawn-check")
        captured: dict[str, object] = {}

        class _Completed:
            returncode = 0

        def fake_run(cmd, check=False, cwd=None, env=None):  # noqa: ANN001
            captured["cmd"] = cmd
            captured["env"] = env
            return _Completed()

        with mock.patch.object(wrapper.subprocess, "run", side_effect=fake_run):
            result = wrapper.build_analyzer(candidate)
        self.assertEqual(result, [str(trusted_built)])
        child_env = captured["env"]
        assert isinstance(child_env, dict)
        self.assertEqual(child_env["CARGO"], str(trusted_cargo))
        self.assertEqual(child_env["RUSTC"], str(trusted_rustc))
        self.assertEqual(child_env["CARGO_BUILD_RUSTC"], str(trusted_rustc))
        path_value = child_env["PATH"]
        self.assertNotIn(str(decoy_bin_dir), path_value)
        self.assertNotIn(os.path.realpath(decoy_bin_dir), path_value)
        self.assertEqual(path_value, str(self.path_dir))
        for value in child_env.values():
            self.assertNotIn(str(decoy_bin_dir), value)
            self.assertNotIn(str(decoy_rustc), value)
            self.assertNotIn(str(decoy_cargo), value)

    def test_r14_p1_6_missing_trusted_rustc_fails_closed(self) -> None:
        # A trusted cargo with no executable sibling/PATH rustc must abort with
        # a RunnerStartupError naming rustc BEFORE any subprocess.run call.
        candidate = self.tmp / "cand-no-rustc"
        candidate.mkdir()
        make_executable(self.path_dir / "cargo")
        (self.tmp / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )

        def forbidden_run(*args, **kwargs):  # noqa: ANN002, ANN003
            raise AssertionError("subprocess.run must not run without a trusted rustc")

        with mock.patch.object(wrapper.subprocess, "run", side_effect=forbidden_run):
            with self.assertRaises(wrapper.RunnerStartupError) as ctx:
                wrapper.build_analyzer(candidate)
        self.assertIn("rustc", str(ctx.exception))

    def test_r14_p1_6_candidate_inside_cargo_home_rejected(self) -> None:
        # CARGO_HOME / RUSTUP_HOME pointing inside the candidate tree are
        # rejected fail-closed with the variable named; main() maps the fault
        # to exit 2 and reports it on stderr.
        candidate = self.tmp / "cand-home"
        candidate.mkdir()
        (self.tmp / "Cargo.toml").write_text(
            '[package]\nname = "spawn-check"\nversion = "0.1.0"\n'
        )
        bad_cargo_home = candidate / "cargo-home"
        bad_cargo_home.mkdir()
        os.environ["CARGO_HOME"] = str(bad_cargo_home)
        self.addCleanup(os.environ.pop, "CARGO_HOME", None)
        with self.assertRaises(wrapper.RunnerStartupError) as ctx:
            wrapper.build_analyzer(candidate)
        self.assertIn("CARGO_HOME", str(ctx.exception))

        good_cargo_home = self.tmp / "trusted-cargo-home"
        good_cargo_home.mkdir()
        bad_rustup_home = candidate / "rustup-home"
        bad_rustup_home.mkdir()
        os.environ["CARGO_HOME"] = str(good_cargo_home)
        os.environ["RUSTUP_HOME"] = str(bad_rustup_home)
        self.addCleanup(os.environ.pop, "RUSTUP_HOME", None)
        with self.assertRaises(wrapper.RunnerStartupError) as ctx2:
            wrapper.build_analyzer(candidate)
        self.assertIn("RUSTUP_HOME", str(ctx2.exception))

        os.environ["CARGO_HOME"] = str(bad_cargo_home)
        buf = io.StringIO()
        with redirect_stderr(buf):
            rc = wrapper.main(["-C", str(candidate), "base", "head", "src/lib.rs"])
        self.assertEqual(rc, wrapper.EXIT_STARTUP_ERROR)
        self.assertEqual(rc, 2)
        self.assertIn("CARGO_HOME", buf.getvalue())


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


CHECK_STATIC_AST_PATH = SCRIPT_DIR / "check-static-ast.sh"


def extract_shell_function(source: str, name: str) -> str:
    """Extract a POSIX-shell function definition (line-anchored closing brace).

    The R6 ``resolve_trusted_utility`` function contains a nested helper whose
    closing brace is indented; the outer function closes with a column-0 ``}``.
    """
    start_marker = f"{name}() {{"
    lines = source.splitlines()
    start = None
    for idx, line in enumerate(lines):
        if line == start_marker or line.startswith(f"{name}() {{"):
            start = idx
            break
    assert start is not None, f"shell function {name} not found in {CHECK_STATIC_AST_PATH}"
    end = None
    for idx in range(start + 1, len(lines)):
        if lines[idx] == "}":
            end = idx
            break
    assert end is not None, f"closing brace for shell function {name} not found"
    return "\n".join(lines[start : end + 1]) + "\n"


class CheckStaticAstResolverExtractionTests(unittest.TestCase):
    """Codex High R6 P1-1: exercise the hardened ``resolve_trusted_utility``
    shell resolver extracted verbatim from ``scripts/check-static-ast.sh``.

    The real gate calls this resolver for ``readlink`` before its later
    ``path_is_inside`` helper exists, so the R6 hardening uses a self-contained
    case-prefix containment check and physicalizes every PATH entry.
    """

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="pr409-r6-wrapper-rtu-")
        self.tmp = Path(self._tmp.name)
        self.shell_src = CHECK_STATIC_AST_PATH.read_text(encoding="utf-8")
        self.fn_src = extract_shell_function(self.shell_src, "resolve_trusted_utility")
        self.driver = self.tmp / "rtu-driver.sh"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_resolver(self, candidate_root: str, path_env: str, tool: str) -> tuple[int, str]:
        """Run the extracted function under dash with controlled globals.

        Returns ``(rc, stdout)`` where stdout is the resolver's printed path
        (empty when the resolver returned 1).
        """
        driver_text = (
            "#!/bin/sh\n"
            "set -u\n"
            + self.fn_src
            + "\n"
            + f"candidate_root={sh_quote(candidate_root)}\n"
            + f"PATH={sh_quote(path_env)}\n"
            + "export PATH\n"
            + f"if _rtu_out=$(resolve_trusted_utility {sh_quote(tool)}); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$_rtu_out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        self.driver.write_text(driver_text, encoding="utf-8")
        result = subprocess.run(
            ["/bin/sh", str(self.driver)],
            capture_output=True,
            text=True,
            check=False,
            env={"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp")},
        )
        if result.returncode != 0:
            raise AssertionError(
                f"extracted resolver driver crashed rc={result.returncode}\nstderr={result.stderr}"
            )
        rc_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("RC=")), "")
        out_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("OUT=")), "")
        rc = int(rc_line[3:]) if rc_line else -1
        out = out_line[4:] if out_line else ""
        return rc, out

    def test_extracted_function_present_and_uses_containment(self) -> None:
        self.assertIn("resolve_trusted_utility() {", self.shell_src)
        # R6 markers: physicalize PATH entries and self-contained prefix check.
        self.assertIn("cd -P -- \"$_rtu_entry\"", self.fn_src)
        self.assertIn("_rtu_path_inside", self.fn_src)
        self.assertIn('"$2" | "$2"/*', self.fn_src)

    @unittest.skipUnless(Path("/usr/bin/readlink").exists(), "Linux FHS host required")
    def test_fixed_seeds_inside_candidate_root_are_skipped(self) -> None:
        # candidate_root=/usr makes BOTH fixed seeds containment hits:
        # /usr/bin/readlink is directly under /usr and /bin/readlink
        # physicalizes through the /bin -> usr/bin symlink to /usr/bin.
        outside_bin = self.tmp / "outsidebin"
        # R11 F7: the outside candidate is a readlink, so the strengthened
        # `_rtu_accept` stdout probe (`readlink -f -- /` must print `/`)
        # requires a FUNCTIONAL mock; a silent `exit 0` placeholder is now
        # correctly rejected and would make the resolver fail closed. The
        # wrapper delegates to the genuine host readlink.
        make_executable(
            outside_bin / "readlink",
            body="#!/bin/sh\nexec /usr/bin/readlink \"$@\"\n",
        )
        rc, out = self.run_resolver("/usr", str(outside_bin), "readlink")
        self.assertEqual(rc, 0, "an outside PATH readlink must be accepted")
        self.assertEqual(Path(out).resolve(), (outside_bin / "readlink").resolve())
        self.assertFalse(
            out.startswith("/usr/") or out.startswith("/bin/"),
            f"contained fixed seed must not be returned: {out}",
        )

    def test_in_candidate_path_entry_skipped_outside_entry_accepted(self) -> None:
        tool = "r6_rtu_probe_unique_tool"
        repo = self.tmp / "repo"
        inside_bin = repo / "fakebin"
        outside_bin = self.tmp / "outsidebin"
        make_executable(inside_bin / tool)
        make_executable(outside_bin / tool)
        # Unique tool name guarantees the hardcoded /usr/bin and /bin seeds
        # are absent, so the PATH loop is exercised directly.
        rc, out = self.run_resolver(
            str(repo), f"{inside_bin}:{outside_bin}", tool
        )
        self.assertEqual(rc, 0)
        self.assertEqual(Path(out).resolve(), (outside_bin / tool).resolve())
        self.assertNotIn(str(repo), out)

        # With ONLY the in-candidate entry the resolver fails closed (rc1).
        rc_only, out_only = self.run_resolver(str(repo), str(inside_bin), tool)
        self.assertEqual(rc_only, 1)
        self.assertEqual(out_only, "")

    def test_symlink_bin_inside_candidate_tree_is_rejected(self) -> None:
        tool = "r6_rtu_probe_symlink_tool"
        repo = self.tmp / "repo"
        inside_bin = repo / "fakebin"
        inside_bin.mkdir(parents=True, exist_ok=True)
        link = inside_bin / tool
        target = Path("/usr/bin/readlink") if Path("/usr/bin/readlink").exists() else Path("/bin/sh")
        link.symlink_to(target)
        # The symlink itself sits in a candidate-contained directory; the
        # physicalized entry check must skip it even though -f/-x follow it.
        rc, out = self.run_resolver(str(repo), str(inside_bin), tool)
        self.assertEqual(rc, 1, f"in-repo symlink tool must be skipped, got {out!r}")
        self.assertEqual(out, "")

    def test_relative_path_entry_is_ignored(self) -> None:
        tool = "r6_rtu_probe_relative_tool"
        make_executable(self.tmp / "relativebin" / tool)
        rc, out = self.run_resolver(
            str(self.tmp / "repo"), "relativebin:./bin", tool
        )
        self.assertEqual(rc, 1)
        self.assertEqual(out, "")

    @unittest.skipUnless(Path("/usr/bin/readlink").exists(), "Linux FHS host required")
    def test_real_repo_resolver_prefers_fixed_system_readlink(self) -> None:
        # Against the real checkout root with a decoy readlink first on PATH,
        # the fixed /usr/bin/readlink seed (outside the repo) wins and the
        # decoy is never selected by the resolver.
        decoy_bin = self.tmp / "decoybin"
        make_executable(decoy_bin / "readlink", body="#!/bin/sh\nexit 99\n")
        repo_root = str(SCRIPT_DIR.parent.resolve())
        rc, out = self.run_resolver(repo_root, f"{decoy_bin}:/usr/bin:/bin", "readlink")
        self.assertEqual(rc, 0)
        self.assertEqual(Path(out).resolve(), Path("/usr/bin/readlink").resolve())
        self.assertNotIn(str(decoy_bin), out)

    # ---- Codex High R7 P1-1: full canonicalization + returned target ----

    def test_r7_p1_1_canonical_accept_markers_present(self) -> None:
        # The R7 rewrite must canonicalize, validate the physical target,
        # and print the canonical path rather than the lexical candidate.
        self.assertIn("_rtu_canonical() {", self.fn_src)
        self.assertIn("_rtu_accept() {", self.fn_src)
        self.assertIn('printf \'%s\\n\' "$_ra_canon"', self.fn_src)
        self.assertIn('[ ! -L "$_ra_canon" ] || return 1', self.fn_src)
        self.assertIn('Codex High R7 P1-1', self.shell_src)

    @unittest.skipUnless(Path("/usr/bin/readlink").exists(), "Linux FHS host required")
    def test_r7_p1_1_outside_symlink_to_outside_target_returns_canonical(self) -> None:
        # The Codex R7 positive shape for the PATH loop with a unique tool
        # name (so the hardcoded /usr/bin/<tool> seeds are absent): a symlink
        # in an outside PATH directory points at a real executable regular
        # file in ANOTHER outside directory. The resolver must accept it and
        # print the verified canonical target, never the symlink pathname.
        tool = "r7_rtu_canon_outside_tool"
        link_bin = self.tmp / "extbin"
        target_bin = self.tmp / "realbin"
        target = make_executable(target_bin / tool, body="#!/bin/sh\nexit 0\n")
        link_bin.mkdir(parents=True, exist_ok=True)
        link = link_bin / tool
        link.symlink_to(target)
        repo = self.tmp / "candidate-repo"
        repo.mkdir()

        rc, out = self.run_resolver(str(repo), str(link_bin), tool)
        self.assertEqual(rc, 0, f"outside symlink to outside target must verify: {out!r}")
        self.assertTrue(out, "resolver must print the canonical target")
        self.assertEqual(
            Path(out).resolve(), target.resolve(),
            f"printed path must be the physical target {target}, got {out!r}",
        )
        self.assertNotEqual(out, str(link), "the symlink pathname must not be returned")
        self.assertFalse(Path(out).is_symlink(), "the printed target must itself be non-symlink")

    @unittest.skipUnless(Path("/usr/bin/readlink").exists(), "Linux FHS host required")
    def test_r7_p1_1_outside_symlink_into_candidate_target_rejected(self) -> None:
        # The exact Codex R7 attack: `/tmp/extbin/<tool> ->
        # $candidate_root/evil_<tool>`. The LINK directory is outside the
        # candidate root (so the entry-dir check passes) but the canonical
        # TARGET is candidate-controlled; the resolver must skip it and fail
        # closed (rc1, empty output) instead of printing the planted path.
        tool = "r7_rtu_evil_in_repo_tool"
        repo = self.tmp / "candidate-repo"
        repo.mkdir()
        evil = make_executable(repo / f"evil_{tool}", body="#!/bin/sh\nexit 13\n")
        link_bin = self.tmp / "extbin"
        link_bin.mkdir(parents=True, exist_ok=True)
        link = link_bin / tool
        link.symlink_to(evil)

        rc, out = self.run_resolver(str(repo), str(link_bin), tool)
        self.assertEqual(rc, 1, f"symlink targeting the candidate root must be rejected: {out!r}")
        self.assertEqual(out, "")

        # The same planting shape for the literal `readlink` name against a
        # candidate_root=/usr (which also containment-hits the fixed seeds):
        # the planted outside readlink symlink into the candidate root must
        # not be returned; the resolver falls through to rc1 because every
        # seed is either contained or the hostile link.
        rl_repo = self.tmp / "usr-like-root"
        rl_repo.mkdir()
        evil_rl = make_executable(rl_repo / "evil_readlink", body="#!/bin/sh\nexit 13\n")
        rl_link_bin = self.tmp / "rl-extbin"
        rl_link_bin.mkdir(parents=True, exist_ok=True)
        rl_link = rl_link_bin / "readlink"
        rl_link.symlink_to(evil_rl)
        rc_rl, out_rl = self.run_resolver(str(rl_repo), str(rl_link_bin), "readlink")
        # Fixed /usr/bin/readlink is outside this scratch candidate root and
        # is a valid seed, so the resolver legitimately returns the SYSTEM
        # readlink rather than the planted one; the planted link must never
        # appear in the output.
        self.assertEqual(rc_rl, 0)
        self.assertEqual(Path(out_rl).resolve(), Path("/usr/bin/readlink").resolve())
        self.assertNotIn(str(rl_link_bin), out_rl)
        self.assertNotIn(str(rl_repo), out_rl)

    def test_r7_p1_1_broken_symlink_and_non_executable_target_skipped(self) -> None:
        tool = "r7_rtu_broken_tool"
        repo = self.tmp / "candidate-repo"
        repo.mkdir()
        link_bin = self.tmp / "extbin"
        link_bin.mkdir(parents=True, exist_ok=True)
        (link_bin / tool).symlink_to(self.tmp / "does-not-exist-target")
        rc, out = self.run_resolver(str(repo), str(link_bin), tool)
        self.assertEqual(rc, 1, "a broken symlink candidate must fail closed")
        self.assertEqual(out, "")

        # A symlink to an existing but non-executable regular file is not an
        # accepted utility.
        tool2 = "r7_rtu_noexec_tool"
        target = self.tmp / "plain-target"
        target.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        target.chmod(0o644)
        link2 = link_bin / tool2
        link2.symlink_to(target)
        rc2, out2 = self.run_resolver(str(repo), str(link_bin), tool2)
        self.assertEqual(rc2, 1, "a non-executable canonical target must be rejected")
        self.assertEqual(out2, "")

    # ---- Codex High R9 P1-1: no unverified candidate execution; fail-closed
    #      canonical_path without a trusted canonicalizer --------------------

    def run_canonical_path(self, path: str, readlink_bin: str = "") -> tuple[int, str]:
        """Run the extracted ``canonical_path`` function under dash.

        Returns ``(rc, stdout)`` where stdout is the printed canonical path
        (empty when the function returned non-zero).
        """
        cp_src = extract_shell_function(self.shell_src, "canonical_path")
        driver_text = (
            "#!/bin/sh\n"
            "set -u\n"
            + cp_src
            + "\n"
            + f"READLINK_BIN={sh_quote(readlink_bin)}\n"
            + f"if _cp_out=$(canonical_path {sh_quote(path)}); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$_cp_out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        driver = self.tmp / "cp-driver.sh"
        driver.write_text(driver_text, encoding="utf-8")
        result = subprocess.run(
            ["/bin/sh", str(driver)],
            capture_output=True,
            text=True,
            check=False,
            env={"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp")},
        )
        if result.returncode != 0:
            raise AssertionError(
                f"extracted canonical_path driver crashed rc={result.returncode}\nstderr={result.stderr}"
            )
        rc_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("RC=")), "")
        out_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("OUT=")), "")
        rc = int(rc_line[3:]) if rc_line else -1
        out = out_line[4:] if out_line else ""
        return rc, out

    def test_r9_p1_1_canonical_path_fails_closed_on_symlink_without_readlink(self) -> None:
        # Codex High R9 P1-1 shape (b): with READLINK_BIN unavailable, a
        # symlink (e.g. a SPAWN_CHECK_BIN override pointing into the
        # candidate tree) must make canonical_path return non-zero instead
        # of printing the lexical symlink path.
        repo = self.tmp / "candidate-repo"
        repo.mkdir(parents=True, exist_ok=True)
        real_bin = make_executable(repo / "spawn-check", body="#!/bin/sh\nexit 0\n")
        link_dir = self.tmp / "linkbin"
        link_dir.mkdir(parents=True, exist_ok=True)
        link = link_dir / "spawn-check"
        link.symlink_to(real_bin)

        rc, out = self.run_canonical_path(str(link), "")
        self.assertEqual(
            rc, 1, f"symlink without a trusted canonicalizer must fail closed, got out={out!r}"
        )
        self.assertEqual(out, "")
        self.assertNotIn(str(link), out)

        # A regular non-symlink file is still physicalized with zero exec.
        rc_file, out_file = self.run_canonical_path(str(real_bin), "")
        self.assertEqual(rc_file, 0, f"regular file must canonicalize without readlink: {out_file!r}")
        self.assertEqual(Path(out_file).resolve(), real_bin.resolve())

        # Positive control: the verified system readlink canonicalizes the
        # same symlink to its real target.
        if Path("/usr/bin/readlink").exists():
            rc_ok, out_ok = self.run_canonical_path(str(link), "/usr/bin/readlink")
            self.assertEqual(rc_ok, 0, f"trusted readlink must canonicalize the symlink: {out_ok!r}")
            self.assertEqual(Path(out_ok).resolve(), real_bin.resolve())

    @unittest.skipUnless(shutil.which("unshare"), "unshare(1) required for namespace canary")
    def test_r9_p1_1_evil_readlink_symlink_never_executed_hidden_seeds(self) -> None:
        # Codex High R9 P1-1 shape (a): in a user+mount namespace the fixed
        # system canonicalizers are hidden (an empty dir is bind-mounted over
        # /usr/bin; /bin -> usr/bin on merged-/usr). A PATH decoy
        # ``readlink`` symlink points at a canary script whose shebang uses
        # a copied dash outside the hidden tree. The hardened resolver has
        # no trusted canonicalizer, must skip the symlink and return RC=1,
        # and the canary file must never be created. The deleted R8
        # self-bootstrap executed the candidate itself and would have run the
        # canary.
        unshare_bin = shutil.which("unshare") or "/usr/bin/unshare"
        probe = subprocess.run(
            [unshare_bin, "-Urm", "/bin/true"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode != 0:
            self.skipTest(
                "unshare user/mount namespace unavailable: " + probe.stderr.strip()
            )
        dash_host = Path("/usr/bin/dash")
        if not dash_host.exists():
            self.skipTest("/usr/bin/dash required as the in-namespace interpreter")

        sb = self.tmp / "ns-canary"
        empty = sb / "empty"
        rootbin = sb / "rootbin"
        cand = sb / "candidate"
        extbin = sb / "extbin"
        empty.mkdir(parents=True)
        rootbin.mkdir(parents=True)
        cand.mkdir(parents=True)
        extbin.mkdir(parents=True)
        dash_in_ns = rootbin / "dash"
        shutil.copy2(dash_host, dash_in_ns)
        dash_in_ns.chmod(0o755)

        canary = sb / "CANARY_EXECUTED"
        evil = cand / "evil_readlink"
        evil.write_text(
            "#!" + str(dash_in_ns) + "\n"
            + "echo evil-readlink-executed > " + sh_quote(str(canary)) + "\n"
            + "exit 13\n",
            encoding="utf-8",
        )
        evil.chmod(0o755)
        (extbin / "readlink").symlink_to(evil)

        driver_text = (
            "#!/bin/sh\n"
            "set -u\n"
            + self.fn_src
            + "\n"
            + f"candidate_root={sh_quote(str(cand))}\n"
            + f"PATH={sh_quote(str(extbin))}\n"
            + "export PATH\n"
            + "unset READLINK_BIN\n"
            + "if _rtu_out=$(resolve_trusted_utility readlink); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$_rtu_out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        driver = sb / "driver.sh"
        driver.write_text(driver_text, encoding="utf-8")
        driver.chmod(0o755)

        wrap_text = (
            "#!/bin/sh\n"
            "set -u\n"
            f"SB={sh_quote(str(sb))}\n"
            "/usr/bin/mount --bind \"$SB/empty\" /usr/bin || exit 70\n"
            "if [ ! -e /usr/bin/readlink ] && [ ! -e /usr/bin/dash ]; then\n"
            "  echo hidden > \"$SB/hide.flag\"\n"
            "fi\n"
            '"$SB/rootbin/dash" "$SB/driver.sh"\n'
        )
        wrap = sb / "ns-wrap.sh"
        wrap.write_text(wrap_text, encoding="utf-8")
        wrap.chmod(0o755)

        # Positive liveness control: the canary script DOES run through the
        # copied dash inside the same hidden-seed namespace.
        control_wrap = sb / "ns-control.sh"
        control_wrap.write_text(
            "#!/bin/sh\n"
            "set -u\n"
            f"SB={sh_quote(str(sb))}\n"
            "/usr/bin/mount --bind \"$SB/empty\" /usr/bin || exit 70\n"
            '"$SB/rootbin/dash" "$SB/candidate/evil_readlink"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        control_wrap.chmod(0o755)
        ns_env = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp")}
        control_run = subprocess.run(
            [unshare_bin, "-Urm", "/bin/sh", str(control_wrap)],
            capture_output=True,
            text=True,
            check=False,
            env=ns_env,
        )
        self.assertEqual(
            control_run.returncode,
            0,
            f"namespace canary control failed rc={control_run.returncode}\nstderr={control_run.stderr}",
        )
        self.assertTrue(canary.exists(), "canary mechanism must be live (evil script runs via copied dash)")
        canary.unlink()

        # The actual hardened-resolver regression run.
        run = subprocess.run(
            [unshare_bin, "-Urm", "/bin/sh", str(wrap)],
            capture_output=True,
            text=True,
            check=False,
            env=ns_env,
        )
        self.assertEqual(
            run.returncode,
            0,
            f"namespace resolver wrap crashed rc={run.returncode}\nstderr={run.stderr}\nstdout={run.stdout}",
        )
        self.assertTrue(
            (sb / "hide.flag").exists(),
            f"/usr/bin bind-hide did not take effect:\nstdout={run.stdout}\nstderr={run.stderr}",
        )
        rc_line = next((ln for ln in run.stdout.splitlines() if ln.startswith("RC=")), "")
        self.assertEqual(
            rc_line,
            "RC=1",
            f"hidden-seed planted readlink must be rejected, stdout={run.stdout!r}",
        )
        self.assertFalse(
            canary.exists(),
            "the planted evil readlink symlink was executed (canary created); "
            "the resolver must never run an unverified candidate",
        )
        # Static guard: the R8 self-bootstrap execution branch is gone.
        self.assertNotIn('"$_rc_path" -f -- "$_rc_path"', self.fn_src)

    # ---- Codex High R10 P2-4: readlink -f probe resume + realpath argv ----

    def test_r10_p2_4_bad_readlink_f_probe_resumes_to_later_good(self) -> None:
        # Codex High R10 P2-4 shape (PATH resume): candidate_root=/usr makes
        # the fixed /usr/bin/readlink and /bin/readlink seeds containment hits
        # (skipped by the fixed-seed loop). The first PATH entry carries a
        # `readlink` shim that is a real executable regular file outside the
        # candidate root but rejects the functional `-f /` probe added to
        # `_rtu_accept`; the resolver must reject it inside accept and RESUME
        # the PATH loop, adopting the later good wrapper that execs the host
        # readlink. The resolved good readlink must then canonicalize a
        # symlinked python3-style entry end to end.
        self.assertIn('if [ "$_rtu_name" = "readlink" ]; then', self.fn_src)
        # Codex High R11 Finding 7: the accept probe uses the exact canonical
        # argv (`-f -- /`) and requires non-empty `/` stdout, not rc-only.
        self.assertIn('"$_ra_canon" -f -- /', self.fn_src)
        self.assertIn('case "$_rl_probe" in', self.fn_src)
        self.assertIn("*realpath)", self.fn_src)
        self.assertIn('"$_rc_seed" -- "$_rc_path"', self.fn_src)
        # The top-level READLINK_BIN discovery carries the same strengthened
        # stdout probe in the full script source.
        self.assertIn('"$READLINK_BIN" -f -- /', self.shell_src)

        bad_bin = self.tmp / "badbin"
        good_bin = self.tmp / "goodbin"
        bad_rl = make_executable(
            bad_bin / "readlink",
            body=(
                "#!/bin/sh\n"
                "if [ \"$1\" = \"-f\" ]; then\n"
                "  echo 'bad readlink: -f unsupported' >&2\n"
                "  exit 1\n"
                "fi\n"
                "exit 0\n"
            ),
        )
        good_rl = make_executable(
            good_bin / "readlink",
            body="#!/bin/sh\nexec /usr/bin/readlink \"$@\"\n",
        )

        rc, out = self.run_resolver("/usr", f"{bad_bin}:{good_bin}", "readlink")
        self.assertEqual(
            rc, 0, f"the later working readlink must be adopted after the bad one fails its probe: {out!r}"
        )
        self.assertTrue(out, "resolver must print the accepted readlink path")
        self.assertEqual(
            Path(out).resolve(), good_rl.resolve(),
            f"expected the later good readlink {good_rl}, got {out!r}",
        )
        self.assertNotIn(str(bad_bin), out, "the probe-rejected bad readlink must never be returned")

        # End-to-end canonicalization of a symlinked interpreter through the
        # resolved (wrapper) readlink: the wrapper forwards `-f -- <link>` to
        # the host readlink and yields the real target.
        py_real_dir = self.tmp / "pyreal"
        py_link_dir = self.tmp / "pylink"
        py_target = make_executable(py_real_dir / "python3", body="#!/bin/sh\nexit 0\n")
        py_link_dir.mkdir(parents=True, exist_ok=True)
        py_link = py_link_dir / "python3"
        py_link.symlink_to(py_target)
        cp_rc, cp_out = self.run_canonical_path(str(py_link), out)
        self.assertEqual(cp_rc, 0, f"resolved readlink must canonicalize the symlinked python3: {cp_out!r}")
        self.assertEqual(
            Path(cp_out).resolve(), py_target.resolve(),
            f"symlinked python3 must resolve to its real target, got {cp_out!r}",
        )

    @unittest.skipUnless(shutil.which("unshare"), "unshare(1) required for namespace canary")
    def test_r10_p2_4_realpath_seed_uses_plain_dash_dash_without_f(self) -> None:
        # Codex High R10 P2-4 shape (realpath argv): GNU realpath 8.30 has
        # NO `-f` option (`realpath -f` exits non-zero). The seed loop must
        # invoke a `realpath` seed as `realpath -- <path>` (never with `-f`).
        # In a user+mount namespace we overlay a non-executable empty file on
        # /usr/bin/readlink (merged-/usr makes /bin/readlink the same dentry),
        # so the readlink seeds are skipped and the REAL host /usr/bin/realpath
        # is the first working canonicalizer. A PATH `readlink` symlink points
        # at an executable target; the resolver must canonicalize it through
        # realpath with the new argv and then pass the readlink `-f /` accept
        # probe against the target. On the pre-fix code the seed loop passed
        # `-f` to realpath, which rejected it, and the resolver returned RC=1.
        unshare_bin = shutil.which("unshare") or "/usr/bin/unshare"
        probe = subprocess.run(
            [unshare_bin, "-Urm", "/bin/true"],
            capture_output=True,
            text=True,
            check=False,
        )
        if probe.returncode != 0:
            self.skipTest("unshare user/mount namespace unavailable: " + probe.stderr.strip())
        if not Path("/usr/bin/realpath").exists():
            self.skipTest("/usr/bin/realpath required for the realpath-seed canary")

        sb = self.tmp / "ns-realpath"
        hide_rl = sb / "hide-readlink"
        real_dir = sb / "realpython"
        ext_bin = sb / "extbin"
        cand = sb / "candidate"
        sb.mkdir(parents=True)
        hide_rl.write_bytes(b"")
        hide_rl.chmod(0o644)
        real_dir.mkdir(parents=True)
        ext_bin.mkdir(parents=True)
        cand.mkdir(parents=True)
        # The symlink target is the candidate tool the accept probe executes.
        # Codex High R11 Finding 7: the probe now runs `-f -- /` and requires
        # non-empty stdout equal to `/`; a bare `exit 0` silent mock would be
        # rejected (correctly) and the canary would no longer reach RC=0. Give
        # the target a minimal correct root-probe answer while it remains a
        # plain script (the realpath seed still canonicalizes the symlink to
        # this target before the accept probe runs).
        target = make_executable(
            real_dir / "readlink",
            body=(
                "#!/bin/sh\n"
                'if [ "$1" = "-f" ]; then\n'
                "  echo /\n"
                "  exit 0\n"
                "fi\n"
                "exit 0\n"
            ),
        )
        link = ext_bin / "readlink"
        link.symlink_to(target)

        driver_text = (
            "#!/bin/sh\n"
            "set -u\n"
            + self.fn_src
            + "\n"
            + f"candidate_root={sh_quote(str(cand))}\n"
            + f"PATH={sh_quote(str(ext_bin))}\n"
            + "export PATH\n"
            + "unset READLINK_BIN\n"
            + "if _rtu_out=$(resolve_trusted_utility readlink); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$_rtu_out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        driver = sb / "driver.sh"
        driver.write_text(driver_text, encoding="utf-8")
        driver.chmod(0o755)

        wrap_text = (
            "#!/bin/sh\n"
            "set -u\n"
            f"SB={sh_quote(str(sb))}\n"
            # Overlay a non-executable empty inode over the host readlink so
            # both fixed readlink seeds fail the `-x` seed gate (merged /bin
            # -> usr/bin shares the dentry).
            "/usr/bin/mount --bind \"$SB/hide-readlink\" /usr/bin/readlink || exit 70\n"
            "if [ -x /usr/bin/readlink ]; then\n"
            "  echo 'readlink overlay did not remove exec bit' >&2\n"
            "  exit 71\n"
            "fi\n"
            '"$SB/driver.sh"\n'
        )
        wrap = sb / "ns-wrap.sh"
        wrap.write_text(wrap_text, encoding="utf-8")
        wrap.chmod(0o755)

        run = subprocess.run(
            [unshare_bin, "-Urm", "/bin/sh", str(wrap)],
            capture_output=True,
            text=True,
            check=False,
            env={"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp")},
        )
        self.assertEqual(
            run.returncode,
            0,
            f"namespace realpath-seed wrap crashed rc={run.returncode}\nstderr={run.stderr}\nstdout={run.stdout}",
        )
        rc_line = next((ln for ln in run.stdout.splitlines() if ln.startswith("RC=")), "")
        out_line = next((ln for ln in run.stdout.splitlines() if ln.startswith("OUT=")), "")
        self.assertEqual(
            rc_line,
            "RC=0",
            f"realpath seed with plain `--` argv must resolve the symlink, stdout={run.stdout!r} stderr={run.stderr!r}",
        )
        out = out_line[4:] if out_line else ""
        self.assertTrue(out, "resolver must print the realpath-canonical target")
        self.assertEqual(
            Path(out).resolve(), target.resolve(),
            f"realpath seed must print the genuine canonical target {target}, got {out!r}",
        )
        self.assertNotEqual(out, str(link), "the symlink pathname must not be returned")
        self.assertFalse(Path(out).is_symlink(), "printed target must be a non-symlink regular file")

    # ---- Codex High R11 Finding 7: silent exit-0 readlink mock must fail the
    #      stdout probe and the resolver must resume to a later working one ----

    def test_r11_p2_silent_exit0_readlink_skipped_for_later_working(self) -> None:
        # A mock readlink that exits 0 but prints NOTHING used to pass the old
        # exit-code-only `-f / >/dev/null` accept probe. It was then adopted
        # as READLINK_BIN and every canonical_path call failed on empty
        # stdout. The strengthened probe runs the exact canonical argv
        # (`-f -- /`), requires non-empty stdout equal to `/`, rejects the
        # silent mock inside `_rtu_accept`, and resumes the PATH search to the
        # later wrapper that execs the host readlink.
        bad_bin = self.tmp / "r11-silent-bad"
        good_bin = self.tmp / "r11-good"
        bad_rl = make_executable(bad_bin / "readlink", body="#!/bin/sh\nexit 0\n")
        good_rl = make_executable(
            good_bin / "readlink",
            body="#!/bin/sh\nexec /usr/bin/readlink \"$@\"\n",
        )

        rc, out = self.run_resolver("/usr", f"{bad_bin}:{good_bin}", "readlink")
        self.assertEqual(
            rc, 0,
            f"the later working readlink must be adopted after the silent mock fails its stdout probe: {out!r}",
        )
        self.assertTrue(out, "resolver must print the accepted readlink path")
        self.assertEqual(
            Path(out).resolve(), good_rl.resolve(),
            f"expected the later good readlink {good_rl}, got {out!r}",
        )
        self.assertNotIn(str(bad_bin), out, "the silent mock must never be returned")
        self.assertNotEqual(Path(out).resolve(), bad_rl.resolve())

        # End-to-end: the adopted wrapper canonicalizes a symlinked entry via
        # the host readlink (the exact operation the silent mock broke).
        py_real_dir = self.tmp / "r11-pyreal"
        py_link_dir = self.tmp / "r11-pylink"
        py_target = make_executable(py_real_dir / "python3", body="#!/bin/sh\nexit 0\n")
        py_link_dir.mkdir(parents=True, exist_ok=True)
        py_link = py_link_dir / "python3"
        py_link.symlink_to(py_target)
        cp_rc, cp_out = self.run_canonical_path(str(py_link), out)
        self.assertEqual(cp_rc, 0, f"adopted readlink must canonicalize the symlink: {cp_out!r}")
        self.assertEqual(
            Path(cp_out).resolve(), py_target.resolve(),
            f"symlinked python3 must resolve to its real target, got {cp_out!r}",
        )

    def test_r11_p2_garbage_stdout_readlink_rejected(self) -> None:
        # A mock that exits 0 but prints a non-root garbage answer for the `/`
        # probe must also be rejected (the probe requires exactly `/`).
        bad_bin = self.tmp / "r11-garbage-bad"
        good_bin = self.tmp / "r11-good2"
        make_executable(
            bad_bin / "readlink",
            body="#!/bin/sh\necho /nonexistent/garbage\nexit 0\n",
        )
        good_rl = make_executable(
            good_bin / "readlink",
            body="#!/bin/sh\nexec /usr/bin/readlink \"$@\"\n",
        )
        rc, out = self.run_resolver("/usr", f"{bad_bin}:{good_bin}", "readlink")
        self.assertEqual(rc, 0, f"garbage probe answer must reject the mock and resume: {out!r}")
        self.assertEqual(Path(out).resolve(), good_rl.resolve())

    def test_r11_p2_top_level_readlink_probe_requires_root_stdout(self) -> None:
        # Static guard for the top-level READLINK_BIN discovery strengthening:
        # the old rc-only probe string must be gone and the new stdout-aware
        # guard must be present in the shipped script.
        self.assertNotIn('"$READLINK_BIN" -f / >/dev/null 2>&1', self.shell_src)
        self.assertNotIn('"$_ra_canon" -f / >/dev/null 2>&1', self.shell_src)
        self.assertIn('_rl_top_probe=$("$READLINK_BIN" -f -- / 2>/dev/null)', self.shell_src)
        self.assertIn('[ "$_rl_top_probe" != "/" ]', self.shell_src)


class CheckStaticAstR14EnvExtractionTests(unittest.TestCase):
    """Codex High R14 P1-6: exercise the new shell env-hardening helpers
    extracted verbatim from ``scripts/check-static-ast.sh`` under dash.

    The helpers depend on the earlier ``canonical_path`` / ``path_is_inside``
    functions; the drivers leave ``READLINK_BIN`` unset so canonicalization
    uses the pure-shell ``cd -P`` path (hermetic ``/usr/bin:/bin`` env).
    """

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="pr409-r14-shell-env-")
        self.tmp = Path(self._tmp.name)
        self.shell_src = CHECK_STATIC_AST_PATH.read_text(encoding="utf-8")
        self.deps_src = "\n".join(
            extract_shell_function(self.shell_src, name)
            for name in ("canonical_path", "path_is_inside", "r14_list_contains")
        )
        self.path_fn = extract_shell_function(self.shell_src, "r14_build_trusted_path")
        self.rustc_fn = extract_shell_function(self.shell_src, "r14_resolve_trusted_rustc")
        self.homes_fn = extract_shell_function(
            self.shell_src, "r14_validate_trusted_tool_homes"
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_sh(self, driver_text: str) -> subprocess.CompletedProcess[str]:
        driver = self.tmp / f"r14-driver-{os.getpid()}-{len(driver_text)}.sh"
        driver.write_text(driver_text, encoding="utf-8")
        result = subprocess.run(
            ["/bin/sh", str(driver)],
            capture_output=True,
            text=True,
            check=False,
            env={"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp")},
        )
        if result.returncode != 0 and "RC=" not in result.stdout:
            raise AssertionError(
                f"r14 shell driver crashed rc={result.returncode}\nstderr={result.stderr}"
            )
        return result

    # Drivers run under `set -u`; canonical_path references $READLINK_BIN, so
    # pin it set-but-empty to select the pure-shell `cd -P` canonicalization.
    DRIVER_PREAMBLE = "#!/bin/sh\nset -u\nREADLINK_BIN=\nexport READLINK_BIN\n"

    @staticmethod
    def parse_rc_out(result: subprocess.CompletedProcess[str]) -> tuple[int, str]:
        rc_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("RC=")), "")
        out_line = next((ln for ln in result.stdout.splitlines() if ln.startswith("OUT=")), "")
        rc = int(rc_line[3:]) if rc_line else -1
        out = out_line[4:] if out_line else ""
        return rc, out

    def test_r14_shell_build_trusted_path_filters_decoys_and_dedups(self) -> None:
        candidate = self.tmp / "candidate"
        candidate.mkdir()
        decoy = candidate / "fakebin"
        decoy.mkdir()
        trusted = self.tmp / "trusted-bin"
        trusted.mkdir()
        other = self.tmp / "other-bin"
        other.mkdir()
        alias = self.tmp / "alias-bin"
        alias.symlink_to(trusted)
        cargo = make_executable(trusted / "cargo")
        path_env = os.pathsep.join(
            [str(decoy), str(trusted), str(alias), str(other)]
        )
        driver = (
            self.DRIVER_PREAMBLE
            + self.deps_src
            + "\n"
            + self.path_fn
            + "\n"
            + f"cand={sh_quote(os.path.realpath(candidate))}\n"
            + f"cargo={sh_quote(str(cargo))}\n"
            + f"PATH={sh_quote(path_env)}\nexport PATH\n"
            + "if out=$(r14_build_trusted_path \"$cand\" \"$cargo\"); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$out\"\n"
            + "else\n"
            + "  printf 'RC=%s\\n' \"$?\"\n"
            + "fi\n"
        )
        result = self.run_sh(driver)
        rc, out = self.parse_rc_out(result)
        self.assertEqual(rc, 0, result.stderr)
        # Cargo lexical dir first; candidate decoy dropped; symlink alias
        # deduped by canonical realpath; the other trusted entry retained.
        self.assertEqual(out, f"{trusted}:{other}")
        self.assertNotIn(str(decoy), out)
        self.assertNotIn(os.path.realpath(decoy), out)

    def test_r14_shell_resolve_trusted_rustc_pins_sibling_and_rejects_decoy(self) -> None:
        candidate = self.tmp / "cand-rustc"
        candidate.mkdir()
        decoy = candidate / "fakebin"
        decoy.mkdir()
        decoy_rustc = make_executable(
            decoy / "rustc", body="#!/bin/sh\necho DECOY-RUSTC >&2\nexit 77\n"
        )
        trusted = self.tmp / "trusted-rust"
        trusted.mkdir()
        make_executable(trusted / "cargo")
        trusted_rustc = make_executable(trusted / "rustc")
        path_env = os.pathsep.join([str(decoy), str(trusted)])
        driver = (
            self.DRIVER_PREAMBLE
            + self.deps_src
            + "\n"
            + self.rustc_fn
            + "\n"
            + f"cand={sh_quote(os.path.realpath(candidate))}\n"
            + f"cargo={sh_quote(str(trusted / 'cargo'))}\n"
            + f"path={sh_quote(path_env)}\n"
            + "if out=$(r14_resolve_trusted_rustc \"$cargo\" \"$path\" \"$cand\"); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        result = self.run_sh(driver)
        rc, out = self.parse_rc_out(result)
        self.assertEqual(rc, 0, result.stderr)
        # The lexical sibling spelling is printed (rustup proxy argv[0] rule).
        self.assertEqual(out, str(trusted_rustc))

        # Fail-closed: only a candidate-inside decoy rustc exists.
        empty_cargo_dir = self.tmp / "empty-cargo-dir"
        empty_cargo_dir.mkdir()
        make_executable(empty_cargo_dir / "cargo")
        decoy_only = candidate / "decoy-rustc-only"
        decoy_only.mkdir()
        make_executable(decoy_only / "rustc")
        driver2 = (
            self.DRIVER_PREAMBLE
            + self.deps_src
            + "\n"
            + self.rustc_fn
            + "\n"
            + f"cand={sh_quote(os.path.realpath(candidate))}\n"
            + f"cargo={sh_quote(str(empty_cargo_dir / 'cargo'))}\n"
            + f"path={sh_quote(str(decoy_only))}\n"
            + "if out=$(r14_resolve_trusted_rustc \"$cargo\" \"$path\" \"$cand\"); then\n"
            + "  printf 'RC=0\\nOUT=%s\\n' \"$out\"\n"
            + "else\n"
            + "  printf 'RC=1\\n'\n"
            + "fi\n"
        )
        result2 = self.run_sh(driver2)
        rc2, out2 = self.parse_rc_out(result2)
        self.assertEqual(rc2, 1)
        self.assertEqual(out2, "")
        self.assertIn("rustc", result2.stderr)
        self.assertNotIn(str(decoy_rustc), out2)

    def test_r14_shell_validate_tool_homes(self) -> None:
        candidate = self.tmp / "cand-homes"
        candidate.mkdir()
        cand_real = os.path.realpath(candidate)
        good_home = self.tmp / "good-cargo-home"
        good_home.mkdir()
        bad_cargo = candidate / "cargo-home"
        bad_cargo.mkdir()
        bad_rustup = candidate / "rustup-home"
        bad_rustup.mkdir()

        def homes_driver(cargo_home: str | None, rustup_home: str | None) -> str:
            lines = [self.DRIVER_PREAMBLE, self.deps_src, "\n", self.homes_fn, "\n"]
            if cargo_home is not None:
                lines.append(f"CARGO_HOME={sh_quote(cargo_home)}; export CARGO_HOME")
            if rustup_home is not None:
                lines.append(f"RUSTUP_HOME={sh_quote(rustup_home)}; export RUSTUP_HOME")
            lines.append(
                f"if r14_validate_trusted_tool_homes {sh_quote(cand_real)}; then "
                "printf 'RC=0\\n'; else printf 'RC=%s\\n' \"$?\"; fi"
            )
            return "\n".join(lines) + "\n"

        # Candidate-inside CARGO_HOME rejected and named.
        r1 = self.run_sh(homes_driver(str(bad_cargo), None))
        self.assertIn("RC=2", r1.stdout)
        self.assertIn("CARGO_HOME", r1.stderr)
        self.assertIn(str(bad_cargo), r1.stderr)

        # Relative CARGO_HOME rejected (must be absolute).
        r2 = self.run_sh(homes_driver("relative-cargo-home", None))
        self.assertIn("RC=2", r2.stdout)
        self.assertIn("CARGO_HOME", r2.stderr)
        self.assertIn("absolute", r2.stderr)

        # Trusted absolute homes outside the candidate pass.
        r3 = self.run_sh(homes_driver(str(good_home), None))
        self.assertIn("RC=0", r3.stdout, r3.stderr)

        # Candidate-inside RUSTUP_HOME rejected and named when CARGO_HOME is good.
        r4 = self.run_sh(homes_driver(str(good_home), str(bad_rustup)))
        self.assertIn("RC=2", r4.stdout)
        self.assertIn("RUSTUP_HOME", r4.stderr)

    def test_r14_shell_main_flow_wiring_static_guard(self) -> None:
        # Ratchet the R14 P1-6 wiring in the shipped script: helper defs,
        # trusted rustc resolution, env pins, empty wrappers, and the
        # in-Python metadata env policy must all be present.
        src = self.shell_src
        for needle in (
            "r14_list_contains() {",
            "r14_build_trusted_path() {",
            "r14_resolve_trusted_rustc() {",
            "r14_validate_trusted_tool_homes() {",
            'TRUSTED_PATH=$(r14_build_trusted_path "$CANDIDATE_ROOT_REAL" "$CARGO_BIN")',
            'RUSTC_BIN=$(r14_resolve_trusted_rustc "$CARGO_BIN" "$TRUSTED_PATH" "$CANDIDATE_ROOT_REAL")',
            'r14_validate_trusted_tool_homes "$CANDIDATE_ROOT_REAL"',
            'export PATH="$TRUSTED_PATH"',
            'export CARGO="$CARGO_BIN"',
            'export RUSTC="$RUSTC_BIN"',
            'export CARGO_BUILD_RUSTC="$RUSTC_BIN"',
            "RUSTC_WRAPPER=",
            "RUSTC_WORKSPACE_WRAPPER=",
            "CARGO_BUILD_RUSTC_WRAPPER=",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=",
            "def sanitized_cargo_env()",
            "METADATA_ENV = sanitized_cargo_env()",
            "env=METADATA_ENV,",
        ):
            self.assertIn(needle, src, f"missing R14 P1-6 wiring: {needle!r}")

    def test_r15_f6_rustup_toolchain_and_metadata_cwd_wiring(self) -> None:
        # Codex High R15 F6 ratchet: both launchers must strip
        # RUSTUP_TOOLCHAIN (shell case arm + embedded Python exact blocklist)
        # and the cargo metadata subprocess must run with cwd=controller_root
        # so a candidate rust-toolchain.toml cannot select the toolchain.
        src = self.shell_src
        self.assertIn(
            "RUSTUP_TOOLCHAIN|",
            src,
            "the shell env-strip case arm must list RUSTUP_TOOLCHAIN",
        )
        self.assertIn(
            '"RUSTUP_TOOLCHAIN",',
            src,
            "the embedded Python _BLOCKED_EXACT_ENV must list RUSTUP_TOOLCHAIN",
        )
        self.assertIn(
            "env=METADATA_ENV,\n            cwd=controller_root,",
            src,
            "the metadata subprocess.run must pass cwd=controller_root",
        )


def sh_quote(value: str) -> str:
    """Quote a string for safe interpolation into a POSIX shell driver."""
    return "'" + value.replace("'", "'\"'\"'") + "'"


if __name__ == "__main__":
    unittest.main(verbosity=2)
