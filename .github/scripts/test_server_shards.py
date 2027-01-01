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

    def test_parse_libtest_list_and_executed_tests(self) -> None:
        listed = server_shards.parse_libtest_list(
            [
                "beta: test\n",
                "alpha: test\n",
                "sub::nested: test\n",
                "ignored_perf: test\n",
                "\n",
                "4 tests, 0 benchmarks\n",
            ]
        )
        self.assertEqual(listed, ["alpha", "beta", "ignored_perf", "sub::nested"])

        with self.assertRaisesRegex(ValueError, "duplicate test name"):
            server_shards.parse_libtest_list(["alpha: test\n", "alpha: test\n", "2 tests, 0 benchmarks\n"])
        with self.assertRaisesRegex(ValueError, "summary reported 3 tests, parsed 2"):
            server_shards.parse_libtest_list(["alpha: test\n", "beta: test\n", "3 tests, 0 benchmarks\n"])
        with self.assertRaisesRegex(ValueError, "benchmark"):
            server_shards.parse_libtest_list(["alpha: test\n", "b1: benchmark\n", "1 test, 1 benchmark\n"])
        with self.assertRaisesRegex(ValueError, "no tests"):
            server_shards.parse_libtest_list(["0 tests, 0 benchmarks\n"])
        # a list that was cut off
        with self.assertRaisesRegex(ValueError, "without its summary line, after 2 tests"):
            server_shards.parse_libtest_list(["alpha: test\n", "beta: test\n"])

        # Executed test parser handles ANSI, should_panic, ignored with reason, FAILED, and ignores failures: dumps.
        executed = server_shards.parse_libtest_executed_tests(
            [
                "running 5 tests\n",
                "test alpha ... \x1b[32mok\x1b[0m\n",
                "test panics_ok - should panic ... ok\n",
                "test ignored_plain ... ignored\n",
                "test ignored_perf ... ignored, perf: writes about 300 MB of synthetic files\n",
                "test sub::fails ... FAILED\n",
                "\n",
                "failures:\n",
                "---- sub::fails stdout ----\n",
                "test spoofed_inside_stdout ... ok\n",
                "test result: FAILED. 2 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            ]
        )
        self.assertEqual(executed, ["alpha", "panics_ok", "ignored_plain", "ignored_perf", "sub::fails"])

    def test_partition_split_tests_balances_weights_and_places_unknown_tests(self) -> None:
        # Use a realistic mix of heavy weighted tests plus brand-new unlisted tests.
        known = list(server_shards.CLINVAR_TEST_DB_WEIGHTS.keys())
        unlisted = ["brand_new_unweighted_test_a", "brand_new_unweighted_test_b"]
        all_tests = sorted(known + unlisted)

        parts = server_shards.partition_split_tests(
            all_tests,
            num_parts=3,
            test_weights=server_shards.CLINVAR_TEST_DB_WEIGHTS,
        )
        self.assertEqual(len(parts), 3)
        flat = [t for p in parts for t in p]
        self.assertEqual(sorted(flat), all_tests)
        self.assertEqual(len(flat), len(set(flat)))
        # Every brand-new unlisted test landed in a part automatically.
        for new_t in unlisted:
            self.assertEqual(sum(new_t in p for p in parts), 1)
        # Deterministic regardless of input order.
        parts_rev = server_shards.partition_split_tests(
            list(reversed(all_tests)),
            num_parts=3,
            test_weights=server_shards.CLINVAR_TEST_DB_WEIGHTS,
        )
        self.assertEqual(parts, parts_rev)
        # Well balanced by DB count (within 2 DBs across all 3 parts).
        db_loads = [
            sum(max(server_shards.CLINVAR_TEST_DB_WEIGHTS.get(t, 1), 1) for t in p)
            for p in parts
        ]
        self.assertLessEqual(max(db_loads) - min(db_loads), 2, db_loads)

    def test_assign_shards_keeps_split_parts_on_different_shards(self) -> None:
        # Even when split parts have tiny weights compared to another binary, separate_groups puts them on distinct shards.
        progs = ["huge:test:a", "clinvar:part-1", "clinvar:part-2", "clinvar:part-3"]
        weights = {"huge:test:a": 500.0, "clinvar:part-1": 1.0, "clinvar:part-2": 1.0, "clinvar:part-3": 1.0}
        shards = server_shards.assign_shards(
            progs,
            num_shards=4,
            weights=weights,
            shard_1_extra=0.0,
            separate_groups=[["clinvar:part-1", "clinvar:part-2", "clinvar:part-3"]],
        )
        shard_of = {p: s for s, plist in shards.items() for p in plist}
        part_shards = {shard_of["clinvar:part-1"], shard_of["clinvar:part-2"], shard_of["clinvar:part-3"]}
        self.assertEqual(len(part_shards), 3, shards)

    def test_verify_split_tests_green_missing_and_doubled(self) -> None:
        def make_split_reports() -> list[dict]:
            base = "ownhealth-genome:test:clinvar"
            all_cv = ["cv_1", "cv_2", "cv_3", "cv_4", "cv_5", "cv_6"]
            expected_progs = sorted(
                [
                    "ownhealth:test:wording_all",
                    "ownhealth:test:deploy",
                    "ownhealth:lib:ownhealth",
                    "ownhealth-mcp:test:audit_chain",
                    "ownhealth-mcp:test:audit_chain:ignored",
                    f"{base}:part-1",
                    f"{base}:part-2",
                    f"{base}:part-3",
                ]
            )
            exp_split = {base: all_cv}

            def split_ran(part_num: int, tests: list[str], ignored: int = 0) -> dict:
                entry = make_ran(f"{base}:part-{part_num}", passed=len(tests) - ignored, ignored=ignored)
                entry["split_of"] = base
                entry["tests_ran"] = list(tests)
                return entry

            return [
                {"name": "lint", "job_ok": True, "duration_secs": 5.0, "ran": [make_ran("ownhealth:test:wording_all", passed=1)]},
                {"name": "deploy", "job_ok": True, "duration_secs": 5.0, "ran": [make_ran("ownhealth:test:deploy", passed=1)]},
                {"name": "mcp-latency", "job_ok": True, "duration_secs": 1.0, "ran": [make_ran("ownhealth-mcp:test:audit_chain:ignored", passed=1)]},
                {
                    "name": "shard-1",
                    "expected_programs": expected_progs,
                    "expected_split_tests": {base: list(all_cv)},
                    "job_ok": True,
                    "duration_secs": 5.0,
                    "ran": [make_ran("ownhealth:lib:ownhealth", passed=2), make_ran("ownhealth-mcp:test:audit_chain", passed=1)],
                },
                {
                    "name": "shard-2",
                    "expected_programs": expected_progs,
                    "expected_split_tests": {base: list(all_cv)},
                    "job_ok": True,
                    "duration_secs": 5.0,
                    "ran": [split_ran(1, ["cv_1", "cv_2"])],
                },
                {
                    "name": "shard-3",
                    "expected_programs": expected_progs,
                    "expected_split_tests": {base: list(all_cv)},
                    "job_ok": True,
                    "duration_secs": 5.0,
                    "ran": [split_ran(2, ["cv_3", "cv_4"])],
                },
                {
                    "name": "shard-4",
                    "expected_programs": expected_progs,
                    "expected_split_tests": {base: list(all_cv)},
                    "job_ok": True,
                    "duration_secs": 5.0,
                    "ran": [split_ran(3, ["cv_5", "cv_6"], ignored=1)],
                },
            ]

        jrs = {"server-lint": "success", "server-deploy": "success", "server-test": "success"}

        # Green: all 6 listed tests ran once across 3 parts on 3 shards.
        ok, errors, totals = server_shards.verify_reports(make_split_reports(), num_shards=4, job_results=jrs)
        self.assertTrue(ok, errors)
        self.assertEqual(totals["split_tests"]["ownhealth-genome:test:clinvar"], {"expected": 6, "executed": 6, "unique": 6})

        # Red 1: missing test (cv_4 omitted from part-2).
        rep_miss = make_split_reports()
        rep_miss[5]["ran"][0]["tests_ran"] = ["cv_3"]
        rep_miss[5]["ran"][0]["passed"] = 1
        ok, errors, _ = server_shards.verify_reports(rep_miss, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("missing tests" in e and "cv_4" in e for e in errors), errors)

        # Red 2: doubled test across two parts (cv_2 ran in both part-1 and part-2).
        rep_dup = make_split_reports()
        rep_dup[5]["ran"][0]["tests_ran"] = ["cv_2", "cv_3", "cv_4"]
        rep_dup[5]["ran"][0]["passed"] = 3
        ok, errors, _ = server_shards.verify_reports(rep_dup, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("tests run more than once" in e and "cv_2" in e for e in errors), errors)

        # Red 3: doubled test within one part.
        rep_self_dup = make_split_reports()
        rep_self_dup[4]["ran"][0]["tests_ran"] = ["cv_1", "cv_1", "cv_2"]
        rep_self_dup[4]["ran"][0]["passed"] = 3
        ok, errors, _ = server_shards.verify_reports(rep_self_dup, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("tests run more than once" in e and "cv_1" in e for e in errors), errors)

        # Red 4: unexpected test not named by --list.
        rep_extra = make_split_reports()
        rep_extra[4]["ran"][0]["tests_ran"] = ["cv_1", "cv_2", "cv_ghost"]
        rep_extra[4]["ran"][0]["passed"] = 3
        ok, errors, _ = server_shards.verify_reports(rep_extra, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("unexpected tests" in e and "cv_ghost" in e for e in errors), errors)

        # Red 5: expected_split_tests disagrees between shards.
        rep_mismatch = make_split_reports()
        rep_mismatch[4]["expected_split_tests"]["ownhealth-genome:test:clinvar"] = ["cv_1", "cv_2", "cv_3"]
        ok, errors, _ = server_shards.verify_reports(rep_mismatch, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("expected_split_tests mismatch" in e for e in errors), errors)

        # Red 6: tests_ran length disagrees with libtest passed+failed+ignored count.
        rep_count = make_split_reports()
        rep_count[4]["ran"][0]["passed"] = 1  # tests_ran still has 2 entries
        ok, errors, _ = server_shards.verify_reports(rep_count, num_shards=4, job_results=jrs)
        self.assertFalse(ok)
        self.assertTrue(any("summary reported" in e for e in errors), errors)

    def test_split_binary_plan_run_and_verify_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Fake libtest-compatible ClinVar binary supporting --list and --exact <names...>.
            # Includes weighted tests, a 1-DB test, a brand-new unlisted test, and an ignored test with reason.
            cv_tests = [
                "a_guardian_reads_only_a_change_that_a_finding_that_shows_supports",
                "the_first_comparison_after_an_upgrade_does_not_depend_on_a_hidden_finding",
                "a_record_with_two_rows_reads_the_same_in_every_order",
                "a_broken_release_stops_the_run_and_blames_no_genome",
                "brand_new_unweighted_clinvar_test",
                "household_of_four_genomes_against_a_3m_record_release",
            ]
            cv_bin = root / "clinvar_bin"
            cv_bin.write_text(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                f"TESTS = {cv_tests!r}\n"
                "IGNORED = {'household_of_four_genomes_against_a_3m_record_release': 'perf: synthetic'}\n"
                "args = sys.argv[1:]\n"
                "if args == ['--list']:\n"
                "    for t in sorted(TESTS): print(f'{t}: test')\n"
                "    print(f'\\n{len(TESTS)} tests, 0 benchmarks')\n"
                "    sys.exit(0)\n"
                "assert args and args[0] == '--exact', f'expected --exact, got {args}'\n"
                "want = set(args[1:])\n"
                "drop = os.environ.get('FAKE_DROP_TEST', '')\n"
                "ran = [t for t in sorted(TESTS) if t in want and t != drop]\n"
                "print(f'\\nrunning {len(ran)} tests')\n"
                "passed = ignored = 0\n"
                "for t in ran:\n"
                "    if t in IGNORED:\n"
                "        print(f'test {t} ... ignored, {IGNORED[t]}')\n"
                "        ignored += 1\n"
                "    else:\n"
                "        print(f'test {t} ... ok')\n"
                "        passed += 1\n"
                "filtered = len(TESTS) - len(ran)\n"
                "print(f'\\ntest result: ok. {passed} passed; 0 failed; {ignored} ignored; 0 measured; {filtered} filtered out; finished in 0.01s')\n",
                encoding="utf-8",
            )
            cv_bin.chmod(0o755)

            simple_bin = root / "simple_bin"
            simple_bin.write_text(
                "#!/bin/sh\n"
                'echo "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"\n',
                encoding="utf-8",
            )
            simple_bin.chmod(0o755)

            targets = [
                ("ownhealth", "wording_all", simple_bin),
                ("ownhealth", "deploy", simple_bin),
                ("ownhealth-mcp", "audit_chain", simple_bin),
                ("ownhealth-genome", "clinvar", cv_bin),
            ]
            packages = []
            for pkg in ("ownhealth", "ownhealth-mcp", "ownhealth-genome"):
                packages.append(
                    {
                        "id": pkg,
                        "name": pkg,
                        "version": "1.0.0",
                        "manifest_path": str(root / "Cargo.toml"),
                        "targets": [{"name": t, "kind": ["test"], "test": True} for p, t, _ in targets if p == pkg],
                    }
                )
            metadata = {
                "workspace_root": tmp,
                "target_directory": str(root / "target"),
                "workspace_members": ["ownhealth", "ownhealth-mcp", "ownhealth-genome"],
                "packages": packages,
            }
            (root / "metadata.json").write_text(json.dumps(metadata), encoding="utf-8")
            msgs = [
                json.dumps(
                    {
                        "reason": "compiler-artifact",
                        "package_id": pkg,
                        "profile": {"test": True},
                        "target": {"name": t, "kind": ["test"]},
                        "executable": str(exe),
                    }
                )
                for pkg, t, exe in targets
            ]
            msgs.append(json.dumps({"reason": "build-finished", "success": True}))
            (root / "messages").write_text("\n".join(msgs) + "\n", encoding="utf-8")

            cargo = root / "bin" / "cargo"
            cargo.parent.mkdir()
            cargo.write_text(
                f'#!/bin/sh\n[ "$1" = metadata ] && exec cat "{root}/metadata.json"\ncat "{root}/messages"\n',
                encoding="utf-8",
            )
            cargo.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"}
            env["PATH"] = f"{cargo.parent}{os.pathsep}{env['PATH']}"

            plan_path = root / "plan.json"
            p_plan = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "plan", "--shards", "4", "--workspace", tmp, "--output", str(plan_path)],
                capture_output=True,
                text=True,
                env=env,
            )
            self.assertEqual(p_plan.returncode, 0, p_plan.stderr)
            plan = json.loads(plan_path.read_text(encoding="utf-8"))
            self.assertEqual(plan["expected_split_tests"]["ownhealth-genome:test:clinvar"], sorted(cv_tests))

            # The 3 clinvar parts must sit on 3 distinct shards and include the brand-new unlisted test.
            part_shards = {
                s for s, pids in plan["shards"].items() if any(p.startswith("ownhealth-genome:test:clinvar:part-") for p in pids)
            }
            self.assertEqual(len(part_shards), 3, plan["shards"])
            assigned = [
                t
                for pid, b in plan["bins"].items()
                if b.get("split_of") == "ownhealth-genome:test:clinvar"
                for t in b["expected_tests"]
            ]
            self.assertEqual(sorted(assigned), sorted(cv_tests))
            self.assertIn("brand_new_unweighted_clinvar_test", assigned)

            # Run all 4 shards + dedicated + latency reports, then verify green.
            reports_dir = root / "reports"
            reports_dir.mkdir()
            for s in range(1, 5):
                p_run = subprocess.run(
                    [
                        sys.executable, str(SCRIPT_PATH), "run-shard",
                        "--plan", str(plan_path), "--shard", str(s),
                        "--workspace", tmp, "--report", str(reports_dir / f"shard-{s}.json"),
                    ],
                    capture_output=True,
                    text=True,
                    env=env,
                )
                self.assertEqual(p_run.returncode, 0, p_run.stderr)

            (reports_dir / "lint.json").write_text(
                json.dumps({"name": "lint", "job_ok": True, "duration_secs": 1.0, "ran": [make_ran("ownhealth:test:wording_all", passed=1)]}),
                encoding="utf-8",
            )
            (reports_dir / "deploy.json").write_text(
                json.dumps({"name": "deploy", "job_ok": True, "duration_secs": 1.0, "ran": [make_ran("ownhealth:test:deploy", passed=1)]}),
                encoding="utf-8",
            )
            (reports_dir / "mcp-latency.json").write_text(
                json.dumps({"name": "mcp-latency", "job_ok": True, "duration_secs": 1.0, "ran": [make_ran("ownhealth-mcp:test:audit_chain:ignored", passed=1)]}),
                encoding="utf-8",
            )

            verify_cmd = [
                sys.executable, str(SCRIPT_PATH), "verify",
                "--reports-dir", str(reports_dir), "--shards", "4",
                "--job-result", "server-lint=success",
                "--job-result", "server-deploy=success",
                "--job-result", "server-test=success",
            ]
            p_ok = subprocess.run(verify_cmd, capture_output=True, text=True, env=env)
            self.assertEqual(p_ok.returncode, 0, p_ok.stderr)
            self.assertIn("Split tests (ownhealth-genome:test:clinvar): 6 / 6 unique", p_ok.stdout)

            # Runtime red control: if the binary silently skips one assigned test, run-shard itself fails!
            drop_shard = next(
                s for s, pids in plan["shards"].items()
                if any("brand_new_unweighted_clinvar_test" in plan["bins"][p].get("expected_tests", []) for p in pids)
            )
            p_drop = subprocess.run(
                [
                    sys.executable, str(SCRIPT_PATH), "run-shard",
                    "--plan", str(plan_path), "--shard", drop_shard,
                    "--workspace", tmp, "--report", str(root / "drop.json"),
                ],
                capture_output=True,
                text=True,
                env={**env, "FAKE_DROP_TEST": "brand_new_unweighted_clinvar_test"},
            )
            self.assertEqual(p_drop.returncode, 1)
            self.assertIn("executed test set mismatch", p_drop.stderr)


if __name__ == "__main__":
    unittest.main()
