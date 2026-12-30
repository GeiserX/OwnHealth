#!/usr/bin/env python3
"""Unit and failure-mode tests for .github/scripts/server-shards.py."""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent / "server-shards.py"
SPEC = importlib.util.spec_from_file_location("server_shards", SCRIPT_PATH)
assert SPEC and SPEC.loader
server_shards = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(server_shards)


def make_ran(prog_id: str, passed: int = 3, failed: int = 0, ignored: int = 0, ok: bool = True) -> dict:
    return {
        "id": prog_id,
        "ok": ok,
        "returncode": 0 if ok else 101,
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "measured": 0,
        "filtered": 0,
        "secs": 0.5,
    }


def make_valid_reports() -> list[dict]:
    expected = sorted(
        [
            "ownhealth:test:wording_all",
            "ownhealth:test:deploy",
            "ownhealth:lib:ownhealth",
            "ownhealth:bin:ownhealth",
            "ownhealth-api:test:records",
            "ownhealth-contract-tests:test:records",
            "ownhealth-mcp:test:audit_chain",
            "ownhealth:doc:ownhealth",
            "ownhealth-mcp:test:audit_chain:ignored",
        ]
    )
    return [
        {
            "name": "lint",
            "job_ok": True,
            "duration_secs": 16.2,
            "ran": [make_ran("ownhealth:test:wording_all", passed=9)],
        },
        {
            "name": "deploy",
            "job_ok": True,
            "duration_secs": 336.7,
            "ran": [make_ran("ownhealth:test:deploy", passed=24)],
        },
        {
            "name": "mcp-latency",
            "job_ok": True,
            "duration_secs": 8.9,
            "ran": [make_ran("ownhealth-mcp:test:audit_chain:ignored", passed=1)],
        },
        {
            "name": "shard-1",
            "expected_programs": expected,
            "job_ok": True,
            "duration_secs": 10.0,
            "ran": [
                make_ran("ownhealth-api:test:records", passed=143),
                make_ran("ownhealth:doc:ownhealth", passed=0),
            ],
        },
        {
            "name": "shard-2",
            "expected_programs": expected,
            "job_ok": True,
            "duration_secs": 5.0,
            "ran": [make_ran("ownhealth:lib:ownhealth", passed=4)],
        },
        {
            "name": "shard-3",
            "expected_programs": expected,
            "job_ok": True,
            "duration_secs": 5.0,
            "ran": [
                make_ran("ownhealth:bin:ownhealth", passed=2),
                make_ran("ownhealth-contract-tests:test:records", passed=0, ignored=5),
            ],
        },
        {
            "name": "shard-4",
            "expected_programs": expected,
            "job_ok": True,
            "duration_secs": 5.0,
            "ran": [make_ran("ownhealth-mcp:test:audit_chain", passed=1, ignored=1)],
        },
    ]


class ServerShardsTests(unittest.TestCase):
    def test_verify_green_counts_programs_and_tests(self) -> None:
        reports = make_valid_reports()
        ok, errors, totals = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertTrue(ok, errors)
        self.assertEqual(errors, [])
        self.assertEqual(totals["expected_programs"], 9)
        self.assertEqual(totals["programs"], 9)
        self.assertEqual(totals["passed"], 9 + 24 + 1 + 143 + 4 + 2 + 1)
        self.assertEqual(totals["ignored"], 6)

    def test_verify_red_when_program_missing(self) -> None:
        reports = make_valid_reports()
        # Drop ownhealth-mcp:test:audit_chain from shard-4
        reports[-1]["ran"] = []
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertFalse(ok)
        self.assertTrue(any("missing programs" in e and "ownhealth-mcp:test:audit_chain" in e for e in errors), errors)

    def test_verify_red_when_program_run_twice(self) -> None:
        reports = make_valid_reports()
        # Run ownhealth:lib:ownhealth again in shard-4
        reports[-1]["ran"].append(make_ran("ownhealth:lib:ownhealth", passed=4))
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertFalse(ok)
        self.assertTrue(
            any("more than once" in e and "ownhealth:lib:ownhealth" in e for e in errors),
            errors,
        )

    def test_verify_red_when_shard_fails(self) -> None:
        reports = make_valid_reports()
        reports[4]["job_ok"] = False
        reports[4]["ran"][0] = make_ran("ownhealth:lib:ownhealth", passed=3, failed=1, ok=False)
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "failure"},
        )
        self.assertFalse(ok)
        self.assertTrue(any("server-test" in e and "failure" in e for e in errors), errors)
        self.assertTrue(any("shard-2" in e and "job_ok=false" in e for e in errors), errors)
        self.assertTrue(any("failed programs" in e and "ownhealth:lib:ownhealth" in e for e in errors), errors)

    def test_verify_red_when_upstream_cancelled_or_skipped(self) -> None:
        reports = make_valid_reports()
        for bad_state in ("cancelled", "skipped", "failure"):
            ok, errors, _ = server_shards.verify_reports(
                reports,
                num_shards=4,
                job_results={"server-lint": "success", "server-deploy": bad_state, "server-test": "success"},
            )
            self.assertFalse(ok)
            self.assertTrue(any("server-deploy" in e and bad_state in e for e in errors), errors)

    def test_verify_red_when_shard_report_missing(self) -> None:
        reports = [r for r in make_valid_reports() if r["name"] != "shard-3"]
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertFalse(ok)
        self.assertTrue(any("missing reports" in e and "shard-3" in e for e in errors), errors)

    def test_verify_red_when_expected_lists_disagree(self) -> None:
        reports = make_valid_reports()
        reports[4]["expected_programs"] = list(reports[4]["expected_programs"]) + ["ownhealth:test:ghost"]
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertFalse(ok)
        self.assertTrue(any("mismatch" in e for e in errors), errors)

    def test_verify_red_when_unexpected_program_runs(self) -> None:
        reports = make_valid_reports()
        reports[4]["ran"].append(make_ran("ownhealth:test:surprise", passed=1))
        ok, errors, _ = server_shards.verify_reports(
            reports,
            num_shards=4,
            job_results={"server-lint": "success", "server-deploy": "success", "server-test": "success"},
        )
        self.assertFalse(ok)
        self.assertTrue(any("unexpected programs" in e and "ownhealth:test:surprise" in e for e in errors), errors)

    def test_assign_shards_balances_recorded_and_unknown_programs(self) -> None:
        progs = ["a:test:big1", "a:test:big2", "a:test:med1", "a:test:med2", "a:test:new1", "a:test:new2"]
        weights = {"a:test:big1": 100.0, "a:test:big2": 90.0, "a:test:med1": 50.0, "a:test:med2": 40.0}
        shards = server_shards.assign_shards(progs, num_shards=2, weights=weights, default_weight=5.0, shard_1_extra=0.0)
        flat = [p for plist in shards.values() for p in plist]
        self.assertEqual(sorted(flat), sorted(progs))
        self.assertEqual(len(flat), len(set(flat)))
        # Determinism check
        shards2 = server_shards.assign_shards(
            list(reversed(progs)), num_shards=2, weights=weights, default_weight=5.0, shard_1_extra=0.0
        )
        self.assertEqual(shards, shards2)
        # Load balance check: 100 + 40 + 5 = 145 vs 90 + 50 + 5 = 145
        load1 = sum(weights.get(p, 5.0) for p in shards["1"])
        load2 = sum(weights.get(p, 5.0) for p in shards["2"])
        self.assertAlmostEqual(load1, 145.0)
        self.assertAlmostEqual(load2, 145.0)

    def test_parse_cargo_messages_distinguishes_kinds_and_sets_bin_exe_and_out_dir(self) -> None:
        metadata = {
            "workspace_root": "/repo/server",
            "target_directory": "/repo/server/target",
            "workspace_members": ["pkg-oh", "pkg-api", "pkg-ct"],
            "packages": [
                {
                    "id": "pkg-oh",
                    "name": "ownhealth",
                    "version": "1.0.6-rc.1",
                    "manifest_path": "/repo/server/crates/ownhealth/Cargo.toml",
                    "authors": ["Alice"],
                    "license": "AGPL-3.0-or-later",
                    "targets": [
                        {"name": "ownhealth", "kind": ["lib"], "doctest": True},
                        {"name": "ownhealth", "kind": ["bin"], "doctest": False},
                    ],
                },
                {
                    "id": "pkg-api",
                    "name": "ownhealth-api",
                    "version": "1.0.6",
                    "manifest_path": "/repo/server/crates/ownhealth-api/Cargo.toml",
                    "targets": [{"name": "ownhealth_api", "kind": ["lib"], "doctest": True}],
                },
                {
                    "id": "pkg-ct",
                    "name": "ownhealth-contract-tests",
                    "version": "1.0.6",
                    "manifest_path": "/repo/contract-tests/Cargo.toml",
                    "targets": [{"name": "ownhealth_contract_tests", "kind": ["lib"], "doctest": True}],
                },
            ],
        }
        messages = [
            {"reason": "build-script-executed", "package_id": "pkg-oh", "out_dir": "/repo/server/target/out"},
            {
                "reason": "compiler-artifact",
                "package_id": "pkg-oh",
                "profile": {"test": False},
                "target": {"name": "ownhealth", "kind": ["bin"]},
                "executable": "/repo/server/target/debug/ownhealth",
            },
            {
                "reason": "compiler-artifact",
                "package_id": "pkg-oh",
                "profile": {"test": True},
                "target": {"name": "ownhealth", "kind": ["lib"]},
                "executable": "/repo/server/target/debug/deps/ownhealth-lib",
            },
            {
                "reason": "compiler-artifact",
                "package_id": "pkg-oh",
                "profile": {"test": True},
                "target": {"name": "ownhealth", "kind": ["bin"]},
                "executable": "/repo/server/target/debug/deps/ownhealth-bin",
            },
            {
                "reason": "compiler-artifact",
                "package_id": "pkg-api",
                "profile": {"test": True},
                "target": {"name": "records", "kind": ["test"]},
                "executable": "/repo/server/target/debug/deps/records-api",
            },
            {
                "reason": "compiler-artifact",
                "package_id": "pkg-ct",
                "profile": {"test": True},
                "target": {"name": "records", "kind": ["test"]},
                "executable": "/repo/server/target/debug/deps/records-ct",
            },
        ]
        bins = server_shards.parse_cargo_messages(messages, metadata)
        self.assertEqual(
            sorted(bins.keys()),
            [
                "ownhealth-api:test:records",
                "ownhealth-contract-tests:test:records",
                "ownhealth:bin:ownhealth",
                "ownhealth:lib:ownhealth",
            ],
        )
        oh_lib = bins["ownhealth:lib:ownhealth"]
        self.assertEqual(oh_lib["manifest_dir"], "/repo/server/crates/ownhealth")
        self.assertEqual(oh_lib["env"]["CARGO_BIN_EXE_ownhealth"], "/repo/server/target/debug/ownhealth")
        self.assertEqual(oh_lib["env"]["OUT_DIR"], "/repo/server/target/out")
        self.assertEqual(oh_lib["env"]["CARGO_PKG_VERSION_PRE"], "rc.1")
        self.assertEqual(bins["ownhealth-api:test:records"]["env"]["CARGO_TARGET_TMPDIR"], "/repo/server/target/tmp")
        docs = server_shards.discover_doctests(metadata)
        self.assertEqual(
            [d["id"] for d in docs],
            [
                "ownhealth-api:doc:ownhealth_api",
                "ownhealth-contract-tests:doc:ownhealth_contract_tests",
                "ownhealth:doc:ownhealth",
            ],
        )

    def test_parse_doctest_output_handles_headers_and_ansi(self) -> None:
        expected_docs = [
            {"id": "ownhealth-imaging:doc:ownhealth_imaging", "package": "ownhealth-imaging", "crate_name": "ownhealth_imaging"},
            {"id": "ownhealth-inbox:doc:ownhealth_inbox", "package": "ownhealth-inbox", "crate_name": "ownhealth_inbox"},
        ]
        lines = [
            "\x1b[1m\x1b[32m   Doc-tests\x1b[0m ownhealth_imaging\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
            "\x1b[1m\x1b[32m   Doc-tests\x1b[0m ownhealth_inbox\n",
            "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        ]
        parsed = server_shards.parse_doctest_output(lines, expected_docs, returncode=0)
        self.assertEqual(len(parsed), 2)
        self.assertEqual(parsed[0]["id"], "ownhealth-imaging:doc:ownhealth_imaging")
        self.assertEqual(parsed[1]["id"], "ownhealth-inbox:doc:ownhealth_inbox")
        self.assertEqual(parsed[1]["ignored"], 1)
        self.assertTrue(all(r["ok"] for r in parsed))

    def test_parse_doctest_output_adds_up_several_summaries_of_one_crate(self) -> None:
        docs = [{"id": f"{c}:doc:{c}", "package": c, "crate_name": c} for c in ("one", "two")]
        line = "test result: {}. {} passed; {} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n"
        header = "   Doc-tests {}\n"
        out = [header.format("one"), line.format("ok", 3, 0), line.format("ok", 2, 0)]
        out += [header.format("two"), line.format("ok", 4, 0)]
        self.assertEqual([r["passed"] for r in server_shards.parse_doctest_output(out, docs, 0)], [5, 4])
        # the first of two summaries fails: the crate fails
        out[1] = line.format("FAILED", 2, 1)
        self.assertEqual([r["ok"] for r in server_shards.parse_doctest_output(out, docs, 101)], [False, True])
        # as many summaries as headers, but both belong to the second crate: the first did not run
        parsed = server_shards.parse_doctest_output(
            [header.format("one"), header.format("two"), line.format("ok", 3, 0), line.format("ok", 1, 0)], docs, 0
        )
        self.assertEqual([(r["id"], r["ok"], r["passed"]) for r in parsed], [("one:doc:one", False, 0), ("two:doc:two", True, 4)])

    def test_doctest_crates_must_have_different_names(self) -> None:
        target = {"name": "same", "kind": ["lib"], "doctest": True}
        packages = [{"id": i, "name": i, "targets": [target]} for i in ("a", "b")]
        with self.assertRaisesRegex(ValueError, "share a name"):
            server_shards.discover_doctests({"workspace_members": ["a", "b"], "packages": packages})

    def test_a_program_without_a_summary_fails(self) -> None:
        summary = "test result: ok. {} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        with tempfile.TemporaryDirectory() as tmp:

            def run(body: str, min_passed: int = 0) -> bool:
                exe = Path(tmp) / "bin"
                exe.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
                exe.chmod(0o755)
                entry = {"id": "a:test:a", "executable": str(exe), "manifest_dir": tmp, "env": {}}
                return server_shards.execute_test_binary(entry, tmp, "", min_passed=min_passed)["ok"]

            # a test that calls std::process::exit(0) ends the program before its summary
            self.assertFalse(run("echo 'running 2 tests'; exit 0"))
            # a target with no tests still prints one
            self.assertTrue(run(f"echo '{summary.format(0)}'"))
            # a dedicated suite must run something
            self.assertFalse(run(f"echo '{summary.format(0)}'", min_passed=1))
            self.assertTrue(run(f"echo '{summary.format(1)}'", min_passed=1))

    def test_plan_and_run_single_with_a_fake_cargo(self) -> None:
        summary = "test result: ok. {} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        names = [("ownhealth", "wording_all"), ("ownhealth", "deploy"), ("ownhealth-mcp", "audit_chain"), ("ownhealth", "app")]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exe = root / "exe"
            exe.write_text(f"#!/bin/sh\necho '{summary.format(1)}'\n", encoding="utf-8")
            exe.chmod(0o755)
            packages = [
                {
                    "id": pkg,
                    "name": pkg,
                    "version": "1.0.0",
                    "manifest_path": str(root / "Cargo.toml"),
                    "targets": [{"name": t, "kind": ["test"], "test": True} for p, t in names if p == pkg],
                }
                for pkg in ("ownhealth", "ownhealth-mcp")
            ]
            gated = {"name": "gated", "kind": ["test"], "test": True, "required-features": ["x"]}
            packages[0]["targets"].append(gated)
            metadata = {
                "workspace_root": tmp,
                "target_directory": str(root / "target"),
                "workspace_members": ["ownhealth", "ownhealth-mcp"],
                "packages": packages,
            }
            (root / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
            built = [
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "package_id": pkg,
                        "profile": {"test": True},
                        "target": {"name": t, "kind": ["test"]},
                        "executable": str(exe),
                    }
                )
                for pkg, t in names
            ]
            done = json.dumps({"reason": "build-finished", "success": True})
            cargo = root / "bin" / "cargo"
            cargo.parent.mkdir()
            cargo.write_text(
                f'#!/bin/sh\n[ "$1" = metadata ] && exec cat "{root}/metadata.json"\ncat "{root}/messages"\n', encoding="utf-8"
            )
            cargo.chmod(0o755)
            env = {**os.environ, "PATH": f"{cargo.parent}{os.pathsep}{os.environ['PATH']}"}

            def run(lines: list[str], *args: str) -> subprocess.CompletedProcess[str]:
                (root / "messages").write_text("\n".join(lines) + "\n", encoding="utf-8")
                cmd = [sys.executable, str(SCRIPT_PATH), *args, "--workspace", tmp]
                return subprocess.run(cmd, capture_output=True, text=True, env=env)

            plan = ["plan", "--shards", "4", "--output", str(root / "plan.json")]
            good = run([*built, done], *plan)
            self.assertEqual(good.returncode, 0, good.stderr)
            self.assertIn("ownhealth:test:gated", good.stdout)
            self.assertEqual(len(json.loads((root / "plan.json").read_text(encoding="utf-8"))["expected_programs"]), 5)
            # one message cut short, one lost, and a build that did not finish: no plan
            for lines, words in (
                ([*built[:3], built[3][:-9], done], "could not be read"),
                ([*built[:3], done], "built no test program for: ownhealth:test:app"),
                (built, "did not report a finished build"),
            ):
                bad = run(lines, *plan)
                self.assertNotEqual(bad.returncode, 0)
                self.assertIn(words, bad.stderr)

            single = ["run-single", "--name", "deploy", "--package", "ownhealth", "--test", "deploy"]
            single += ["--report", str(root / "deploy.json")]
            ran = run([built[1], done], *single)
            self.assertEqual(ran.returncode, 0, ran.stderr)
            exe.write_text(f"#!/bin/sh\necho '{summary.format(0)}'\n", encoding="utf-8")
            self.assertEqual(run([built[1], done], *single).returncode, 1)

    def test_cli_verify_and_run_shard_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pkg_dir = root / "crate_a"
            pkg_dir.mkdir()
            target_dir = root / "target"
            target_dir.mkdir()

            def write_fake_bin(name: str, body: str) -> Path:
                p = root / name
                p.write_text("#!/bin/sh\n" + body, encoding="utf-8")
                p.chmod(p.stat().st_mode | stat.S_IXUSR)
                return p

            # Binary 1 verifies cwd, Cargo env, and args.
            ok_bin = write_fake_bin(
                "ok_bin",
                f'test "$PWD" = "{pkg_dir}" || exit 2\n'
                f'test "$CARGO_MANIFEST_DIR" = "{pkg_dir}" || exit 3\n'
                'test "$CARGO_PKG_NAME" = "crate-a" || exit 4\n'
                'echo "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"\n',
            )
            fail_bin = write_fake_bin(
                "fail_bin",
                'echo "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s"\n'
                "exit 101\n",
            )
            lat_bin = write_fake_bin(
                "lat_bin",
                'test "$1" = "--ignored" || exit 5\n'
                'echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s"\n',
            )
            empty_lat_bin = write_fake_bin(
                "empty_lat_bin",
                'echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"\n',
            )

            base_env = {"CARGO_MANIFEST_DIR": str(pkg_dir), "CARGO_PKG_NAME": "crate-a"}
            plan = {
                "workspace_root": str(root),
                "target_directory": str(target_dir),
                "rustc_sysroot_lib": "",
                "num_shards": 1,
                "expected_programs": [
                    "crate-a:test:fail_one",
                    "crate-a:test:ok_one",
                    "ownhealth-mcp:test:audit_chain:ignored",
                    "ownhealth:test:deploy",
                    "ownhealth:test:wording_all",
                ],
                "expected_docs": [],
                "bins": {
                    "crate-a:test:fail_one": {
                        "id": "crate-a:test:fail_one",
                        "executable": str(fail_bin),
                        "manifest_dir": str(pkg_dir),
                        "env": base_env,
                    },
                    "crate-a:test:ok_one": {
                        "id": "crate-a:test:ok_one",
                        "executable": str(ok_bin),
                        "manifest_dir": str(pkg_dir),
                        "env": base_env,
                    },
                    "ownhealth-mcp:test:audit_chain": {
                        "id": "ownhealth-mcp:test:audit_chain",
                        "executable": str(lat_bin),
                        "manifest_dir": str(pkg_dir),
                        "env": base_env,
                    },
                },
                "shards": {"1": ["crate-a:test:fail_one", "crate-a:test:ok_one"]},
            }
            plan_path = root / "plan.json"
            plan_path.write_text(json.dumps(plan), encoding="utf-8")

            # run-shard must continue past fail_one (--no-fail-fast) and run ok_one too, then exit 1.
            shard_rep = root / "shard-1.json"
            proc = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "run-shard", "--plan", str(plan_path), "--shard", "1", "--report", str(shard_rep)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 1)
            rep_data = json.loads(shard_rep.read_text(encoding="utf-8"))
            self.assertFalse(rep_data["job_ok"])
            self.assertEqual([r["id"] for r in rep_data["ran"]], ["crate-a:test:fail_one", "crate-a:test:ok_one"])
            self.assertFalse(rep_data["ran"][0]["ok"])
            self.assertTrue(rep_data["ran"][1]["ok"])

            # run-latency passes --ignored and succeeds with >= 1 passed test.
            lat_rep = root / "mcp-latency.json"
            proc_lat = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "run-latency", "--plan", str(plan_path), "--report", str(lat_rep)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_lat.returncode, 0, proc_lat.stderr)
            self.assertEqual(json.loads(lat_rep.read_text(encoding="utf-8"))["ran"][0]["passed"], 1)

            # run-latency must fail if 0 tests passed (e.g. #[ignore] removed).
            plan["bins"]["ownhealth-mcp:test:audit_chain"]["executable"] = str(empty_lat_bin)
            plan_path.write_text(json.dumps(plan), encoding="utf-8")
            proc_empty = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "run-latency", "--plan", str(plan_path), "--report", str(lat_rep)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc_empty.returncode, 1)

            # CLI verify test across reports directory (missing, duplicate, failing shard).
            reports_dir = root / "reports"
            reports_dir.mkdir()
            valid = make_valid_reports()
            for r in valid:
                (reports_dir / f"{r['name']}.json").write_text(json.dumps(r), encoding="utf-8")

            def run_verify(extra_job_results: list[str] | None = None) -> subprocess.CompletedProcess[str]:
                jrs = extra_job_results or [
                    "--job-result", "server-lint=success",
                    "--job-result", "server-deploy=success",
                    "--job-result", "server-test=success",
                ]
                return subprocess.run(
                    [sys.executable, str(SCRIPT_PATH), "verify", "--reports-dir", str(reports_dir), "--shards", "4", *jrs],
                    capture_output=True,
                    text=True,
                    env={k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"},
                )

            # Green baseline
            res_ok = run_verify()
            self.assertEqual(res_ok.returncode, 0, res_ok.stderr)
            self.assertIn("Executed programs:         9", res_ok.stdout)
            self.assertIn("Tests passed:              184", res_ok.stdout)

            # Red control 1: missing program
            s4 = json.loads((reports_dir / "shard-4.json").read_text(encoding="utf-8"))
            s4["ran"] = []
            (reports_dir / "shard-4.json").write_text(json.dumps(s4), encoding="utf-8")
            res_miss = run_verify()
            self.assertEqual(res_miss.returncode, 1)
            self.assertIn("missing programs", res_miss.stderr)

            # Restore shard-4; Red control 2: program run twice
            (reports_dir / "shard-4.json").write_text(json.dumps(valid[-1]), encoding="utf-8")
            s2 = json.loads((reports_dir / "shard-2.json").read_text(encoding="utf-8"))
            s2["ran"].append(make_ran("ownhealth:bin:ownhealth", passed=2))
            (reports_dir / "shard-2.json").write_text(json.dumps(s2), encoding="utf-8")
            res_dup = run_verify()
            self.assertEqual(res_dup.returncode, 1)
            self.assertIn("more than once", res_dup.stderr)

            # Restore shard-2; Red control 3: failing shard
            (reports_dir / "shard-2.json").write_text(json.dumps(valid[4]), encoding="utf-8")
            s2_fail = json.loads((reports_dir / "shard-2.json").read_text(encoding="utf-8"))
            s2_fail["job_ok"] = False
            s2_fail["ran"][0]["ok"] = False
            s2_fail["ran"][0]["failed"] = 1
            s2_fail["ran"][0]["returncode"] = 101
            (reports_dir / "shard-2.json").write_text(json.dumps(s2_fail), encoding="utf-8")
            res_fail = run_verify(
                ["--job-result", "server-lint=success", "--job-result", "server-deploy=success", "--job-result", "server-test=failure"]
            )
            self.assertEqual(res_fail.returncode, 1)
            self.assertIn("failed programs", res_fail.stderr)


if __name__ == "__main__":
    unittest.main()
