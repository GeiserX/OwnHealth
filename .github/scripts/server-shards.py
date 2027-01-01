#!/usr/bin/env python3
"""Split OwnHealth's Cargo workspace test suite across CI shards and verify full coverage.

Subcommands:
  plan        Compile workspace tests (--no-run --message-format=json), discover doc-tests
              via cargo metadata, and deterministically partition shardable test binaries.
  run-shard   Run one shard's assigned binaries (no-fail-fast) plus workspace doc-tests on
              shard 1, preserving Cargo's working directory, environment, and arguments.
  run-latency Run the ignored MCP latency budget binary alone from the compiled plan.
  run-single  Compile and run one dedicated integration test target (lint wording, deploy).
  verify      Fail if any upstream job was not success, if any report or program failed, or
              if the executed program set differs from Cargo's listed set (missing/duplicate).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path
from typing import Any

# Dedicated targets run in their own jobs (server-lint and server-deploy), excluded from the
# 4 test shards so every program listed by Cargo runs once and only once.
DEDICATED_PROGRAMS: dict[str, str] = {
    "ownhealth:test:wording_all": "lint",
    "ownhealth:test:deploy": "deploy",
}

# The MCP latency budget test is #[ignore]d in the default suite and runs alone with --ignored.
LATENCY_SOURCE_ID = "ownhealth-mcp:test:audit_chain"
LATENCY_PROGRAM_ID = "ownhealth-mcp:test:audit_chain:ignored"

# Shard 1 also runs workspace doc-tests (~6 s) and the MCP latency budget step (~9 s).
SHARD_1_EXTRA_SECS = 15.0

# Safe fallback weight for any program without a recorded duration (new tests distribute
# round-robin across shards rather than piling onto one shard).
DEFAULT_UNKNOWN_SECS = 2.0

# Recorded durations (seconds, >= 5.0 s) from ubuntu-latest CI run 52723619649. The ClinVar and
# minor rule programs are from run 52972308403, where clinvar was cut off after 1210 s: estimated.
# Used ONLY for load-balancing weights; the set of programs to run always comes from Cargo.
RECORDED_SECS: dict[str, float] = {
    "ownhealth-genome:test:clinvar": 1900.0,
    "ownhealth-api:test:records": 233.4,
    "ownhealth-api:test:review": 195.8,
    "ownhealth-ocr:test:scanner_ocr_layer": 151.7,
    "ownhealth-devices:lib:ownhealth_devices": 135.8,
    "ownhealth-ocr:test:ocr_off": 113.8,
    "ownhealth-ops:test:backup_minor_rule": 114.8,
    "ownhealth:test:clinvar_upgrade": 91.3,
    "ownhealth-ops:test:backup": 88.2,
    "ownhealth-api:test:cycle_history": 63.8,
    "ownhealth:test:summary_pdf": 63.2,
    "ownhealth-api:test:cycle_reach": 60.1,
    "ownhealth-ocr:test:ocr_job": 52.2,
    "ownhealth-api:test:clinical_archive": 51.5,
    "ownhealth-api:test:break_glass": 50.6,
    "ownhealth-mcp:test:mcp_v2_care_plans": 50.6,
    "ownhealth:test:partition": 46.9,
    "ownhealth-mcp:test:genome_gene_hidden": 45.2,
    "ownhealth-mcp:test:mcp_v2_records": 42.1,
    "ownhealth-ingest-structured:test:fhir_import": 41.1,
    "ownhealth:test:ops_cli": 39.2,
    "ownhealth-genome:test:lookup": 38.8,
    "ownhealth-ingest-structured:test:shared_family": 35.0,
    "ownhealth-api:test:private_records": 34.5,
    "ownhealth-inbox:test:email": 34.5,
    "ownhealth-api:test:family_history": 34.2,
    "ownhealth-api:test:imports": 33.9,
    "ownhealth-devices:test:hae": 32.1,
    "ownhealth-ingest-structured:test:smart_fake": 32.1,
    "ownhealth-devices:test:takeout_fitbit": 30.1,
    "ownhealth-ingest-pdf:test:import": 29.5,
    "ownhealth-core:lib:ownhealth_core": 28.3,
    "ownhealth-imaging:test:dicom_import": 28.2,
    "ownhealth-mcp:test:mcp_v2_family_policy": 26.2,
    "ownhealth-api:test:claim_gaps": 24.5,
    "ownhealth-normalize:test:db": 24.2,
    "ownhealth-ingest-structured:test:jobs": 23.4,
    "ownhealth-api:test:drug_check_hla": 22.2,
    "ownhealth-devices:test:garmin_zip": 22.1,
    "ownhealth-api:test:shl_share": 22.0,
    "ownhealth-devices:test:fit": 21.8,
    "ownhealth-devices:test:saved_upload": 20.5,
    "ownhealth-mcp:test:propose": 20.2,
    "ownhealth-api:test:documents": 20.0,
    "ownhealth-ingest-pdf:test:spanish_layouts": 19.8,
    "ownhealth-ingest-pdf:test:eval": 19.3,
    "ownhealth-rules:test:drug_check": 19.2,
    "ownhealth-mcp:test:tools": 19.1,
    "ownhealth-imaging:test:imaging_sweep": 18.2,
    "ownhealth-api:test:profile_delete_blobs": 17.4,
    "ownhealth-mcp:test:pending_paging": 16.5,
    "ownhealth-genome:test:ingest": 16.4,
    "ownhealth-mcp:test:budget": 16.1,
    "ownhealth-ingest-structured:test:ccda": 15.1,
    "ownhealth:test:imaging_proxy": 15.1,
    "ownhealth:test:review_lock_order": 15.1,
    "ownhealth-ops:test:export": 14.8,
    "ownhealth-devices:test:cgm_csv": 14.6,
    "ownhealth-api:test:linked_sensitive": 14.2,
    "ownhealth-api:test:source_printed": 14.2,
    "ownhealth-ingest-structured:test:shc": 13.4,
    "ownhealth-ops:test:audit_anchor": 13.3,
    "ownhealth-ops:test:export_sensitive": 13.1,
    "ownhealth-core:test:connector_oauth": 13.0,
    "ownhealth-ingest-structured:test:fhir_pull": 12.7,
    "ownhealth-api:test:summary_check": 12.5,
    "ownhealth-mcp:test:minimal_leaks": 12.5,
    "ownhealth-ops:test:seal_legacy": 12.1,
    "ownhealth-genome:test:findings": 12.0,
    "ownhealth-mcp:test:mcp_v2_notes": 12.0,
    "ownhealth-mcp:test:genome_file_codes": 11.9,
    "ownhealth-ingest-structured:test:bluebutton_fake": 11.8,
    "ownhealth-mcp:test:injection": 11.8,
    "ownhealth-api:test:observations": 11.3,
    "ownhealth-core:test:db_jobs": 11.2,
    "ownhealth-ingest-structured:test:storage": 11.2,
    "ownhealth-ops:lib:ownhealth_ops": 11.2,
    "ownhealth-core:test:family_gate_scan": 11.1,
    "ownhealth-api:test:agent_reading_moves": 10.8,
    "ownhealth-api:test:imaging_import": 10.7,
    "ownhealth-api:test:wearables": 10.4,
    "ownhealth-api:test:summary": 10.2,
    "ownhealth-devices:test:feed_silence": 10.2,
    "ownhealth-api:test:auth_family": 9.3,
    "ownhealth-api:test:profile_identity": 9.3,
    "ownhealth-rules:test:prevention": 9.2,
    "ownhealth-mcp:test:document_catalogue": 9.1,
    "ownhealth-mcp:test:agent_usability": 8.9,
    "ownhealth-api:test:connectors": 8.8,
    "ownhealth-core:test:db_core": 8.7,
    "ownhealth:test:blob_claims": 8.6,
    "ownhealth-mcp:test:list_records_paging": 8.3,
    "ownhealth-mcp:test:agent_extraction": 8.1,
    "ownhealth-genome:test:genome_screen": 8.0,
    "ownhealth-mcp:test:genome_finding_text": 7.9,
    "ownhealth-api:test:family_fhir": 7.8,
    "ownhealth-core:test:connector_profiles": 7.8,
    "ownhealth-api:test:ice_card": 7.7,
    "ownhealth-core:test:db_documents": 7.7,
    "ownhealth-mcp:test:genome_site_flag": 7.6,
    "ownhealth-api:test:due_actions": 7.5,
    "ownhealth-api:test:ingest_inboxes": 7.3,
    "ownhealth-genome:test:unread": 7.3,
    "ownhealth-ingest-structured:test:shl_receive": 7.3,
    "ownhealth-api:test:genome": 7.2,
    "ownhealth-ingest-structured:test:apple_health": 7.2,
    "ownhealth-api:test:amended_sensitive": 7.1,
    "ownhealth-api:test:family_hints": 7.0,
    "ownhealth:test:app": 7.0,
    "ownhealth-core:test:issuer_surfaces": 6.9,
    "ownhealth-core:test:keyring_file": 6.7,
    "ownhealth-mcp:test:observation_query": 6.7,
    "ownhealth-mcp:test:drug_check_hla": 6.5,
    "ownhealth-devices:test:nightscout": 6.3,
    "ownhealth-api:test:visit_questions": 6.2,
    "ownhealth-api:test:inbox_email": 6.1,
    "ownhealth-rules:test:state": 6.1,
    "ownhealth-api:test:closure_deadlocks": 6.0,
    "ownhealth-core:test:queue_health": 6.0,
    "ownhealth-devices:test:strava_zip": 6.0,
    "ownhealth-ingest-structured:test:brands": 6.0,
    "ownhealth-mcp:test:mcp_v2_health_log": 6.0,
    "ownhealth-auth:test:household": 5.9,
    "ownhealth-mcp:test:python_client": 5.9,
    "ownhealth-api:test:connector_wizard": 5.8,
    "ownhealth-api:test:genome_site_flag": 5.8,
    "ownhealth-core:test:db_inboxes": 5.8,
    "ownhealth-api:test:sensitive_scope": 5.7,
    "ownhealth-ingest-structured:test:fhir_visit_reexport": 5.7,
    "ownhealth-api:test:family_gedcom": 5.6,
    "ownhealth-genome:test:clinvar_fetch": 5.6,
    "ownhealth-api:test:review_page": 5.5,
    "ownhealth-devices:test:moved_files": 5.5,
    "ownhealth-api:test:ics_feed": 5.4,
    "ownhealth-api:test:ips_export": 5.4,
    "ownhealth-api:test:keyring_shredding": 5.4,
    "ownhealth-ops:test:demo": 5.4,
    "ownhealth-mcp:test:access": 5.3,
    "ownhealth:test:blob_holders": 5.3,
    "ownhealth-api:test:core_routes": 5.2,
    "ownhealth-api:test:genome_events": 5.2,
    "ownhealth-devices:test:cgm_markers": 5.2,
    "ownhealth-rules:test:perf": 5.2,
    "ownhealth-mcp:test:issuer": 5.1,
    "ownhealth-api:test:genome_couple": 5.0,
    "ownhealth-api:test:household_provenance": 5.0,
    "ownhealth-ops:test:gaps": 5.0,
}

ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
TEST_RESULT_RE = re.compile(
    r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; "
    r"(\d+) measured; (\d+) filtered out; finished in ([\d.]+)s$"
)
DOC_TEST_HEADER_RE = re.compile(r"^\s*Doc-tests\s+(\S+)\s*$")
LIB_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}
DOCTEST_KINDS = {"lib", "rlib", "dylib", "proc-macro"}


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def canonical_kind(kinds: list[str]) -> str:
    for kind in kinds:
        if kind in LIB_KINDS:
            return "lib"
    for preferred in ("bin", "test", "example", "bench"):
        if preferred in kinds:
            return preferred
    return kinds[0] if kinds else "unknown"


def split_semver(version: str) -> tuple[str, str, str, str]:
    base = version.split("+", 1)[0]
    if "-" in base:
        core, pre = base.split("-", 1)
    else:
        core, pre = base, ""
    parts = (core.split(".") + ["", "", ""])[:3]
    return parts[0], parts[1], parts[2], pre


def package_cargo_env(
    pkg: dict[str, Any],
    crate_name: str,
    kind: str,
    target_directory: str,
    bin_exes: dict[str, str],
    out_dir: str | None,
) -> dict[str, str]:
    """Build the Cargo runtime environment variables for a test binary."""
    manifest_path = str(pkg["manifest_path"])
    manifest_dir = str(Path(manifest_path).parent)
    major, minor, patch, pre = split_semver(str(pkg.get("version", "")))
    env: dict[str, str] = {
        "CARGO_MANIFEST_DIR": manifest_dir,
        "CARGO_MANIFEST_PATH": manifest_path,
        "CARGO_PKG_NAME": str(pkg["name"]),
        "CARGO_PKG_VERSION": str(pkg.get("version", "")),
        "CARGO_PKG_VERSION_MAJOR": major,
        "CARGO_PKG_VERSION_MINOR": minor,
        "CARGO_PKG_VERSION_PATCH": patch,
        "CARGO_PKG_VERSION_PRE": pre,
        "CARGO_PKG_AUTHORS": ":".join(pkg.get("authors") or []),
        "CARGO_PKG_DESCRIPTION": str(pkg.get("description") or ""),
        "CARGO_PKG_HOMEPAGE": str(pkg.get("homepage") or ""),
        "CARGO_PKG_REPOSITORY": str(pkg.get("repository") or ""),
        "CARGO_PKG_LICENSE": str(pkg.get("license") or ""),
        "CARGO_PKG_LICENSE_FILE": str(pkg.get("license_file") or ""),
        "CARGO_PKG_RUST_VERSION": str(pkg.get("rust_version") or ""),
        "CARGO_PKG_README": str(pkg.get("readme") or ""),
        "CARGO_CRATE_NAME": crate_name,
    }
    if kind == "test":
        env["CARGO_TARGET_TMPDIR"] = str(Path(target_directory) / "tmp")
    if out_dir:
        env["OUT_DIR"] = out_dir
    for bin_name, exe_path in sorted(bin_exes.items()):
        env[f"CARGO_BIN_EXE_{bin_name}"] = exe_path
    return env


def build_runtime_env(
    base_env: dict[str, str],
    bin_env: dict[str, str],
    target_directory: str,
    rustc_sysroot_lib: str,
) -> dict[str, str]:
    """Merge Cargo's test runtime variables and library search paths onto base_env.

    Not covered, because no workspace crate has a build script: the variables and native library
    directories that a build script sets.
    """
    env = dict(base_env)
    env["CARGO"] = shutil.which("cargo") or env.get("CARGO", "cargo")
    env.update(bin_env)

    # Prepend Cargo's dynamic library search paths, in its order.
    lib_var = "DYLD_FALLBACK_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
    extra_dirs = [
        str(Path(target_directory) / "debug"),
        str(Path(target_directory) / "debug" / "deps"),
    ]
    if rustc_sysroot_lib:
        extra_dirs.append(rustc_sysroot_lib)
    existing = env.get(lib_var, "")
    if existing:
        extra_dirs.append(existing)
    env[lib_var] = os.pathsep.join(extra_dirs)
    return env


def discover_doctests(metadata: dict[str, Any]) -> list[dict[str, str]]:
    """Return every workspace library target with doctest=true from cargo metadata."""
    members = set(metadata.get("workspace_members") or [])
    docs: list[dict[str, str]] = []
    for pkg in metadata.get("packages") or []:
        if members and pkg["id"] not in members:
            continue
        for target in pkg.get("targets") or []:
            if not target.get("doctest", False):
                continue
            if not (set(target.get("kind") or []) & DOCTEST_KINDS):
                continue
            crate_name = str(target["name"]).replace("-", "_")
            docs.append(
                {
                    "id": f"{pkg['name']}:doc:{crate_name}",
                    "package": str(pkg["name"]),
                    "crate_name": crate_name,
                }
            )
    docs.sort(key=lambda item: item["id"])
    names = [doc["crate_name"] for doc in docs]
    twice = sorted({name for name in names if names.count(name) > 1})
    if twice:
        # Cargo's `Doc-tests <crate>` header names the crate only, so its results would be ambiguous.
        raise ValueError(f"doc-test crates share a name: {twice}")
    return docs


def unbuilt_test_targets(metadata: dict[str, Any], bins: dict[str, dict[str, Any]]) -> tuple[list[str], list[str]]:
    """Test targets of the workspace manifests that Cargo built no program for.

    Returns (missing, not built because the target has required-features). The plan fails on the first
    list, so a lost Cargo message cannot take a program out of every shard's list.
    """
    members = set(metadata.get("workspace_members") or [])
    missing: list[str] = []
    gated: list[str] = []
    for pkg in metadata.get("packages") or []:
        if members and pkg["id"] not in members:
            continue
        for target in pkg.get("targets") or []:
            if not target.get("test", False):
                continue
            prog_id = f"{pkg['name']}:{canonical_kind(list(target.get('kind') or []))}:{target['name']}"
            if prog_id not in bins:
                (gated if target.get("required-features") else missing).append(prog_id)
    return sorted(missing), sorted(gated)


def parse_cargo_messages(
    messages: list[dict[str, Any]],
    metadata: dict[str, Any],
) -> dict[str, dict[str, Any]]:
    """Extract compiled test binaries and their Cargo runtime metadata from JSON messages."""
    members = set(metadata.get("workspace_members") or [])
    pkgs_by_id = {pkg["id"]: pkg for pkg in (metadata.get("packages") or [])}
    target_directory = str(metadata["target_directory"])

    bin_exes: dict[str, dict[str, str]] = defaultdict(dict)
    out_dirs: dict[str, str] = {}
    raw_tests: list[dict[str, Any]] = []

    for msg in messages:
        reason = msg.get("reason")
        if reason == "build-script-executed":
            pkg_id = msg.get("package_id")
            out_dir = msg.get("out_dir")
            if pkg_id and out_dir:
                out_dirs[pkg_id] = str(out_dir)
            continue
        if reason != "compiler-artifact":
            continue
        exe = msg.get("executable")
        if not exe:
            continue
        pkg_id = msg.get("package_id")
        if members and pkg_id not in members:
            continue
        if pkg_id not in pkgs_by_id:
            continue
        target = msg.get("target") or {}
        kinds = list(target.get("kind") or [])
        is_test = bool((msg.get("profile") or {}).get("test", False))
        if not is_test:
            if "bin" in kinds:
                bin_exes[pkg_id][str(target["name"])] = str(exe)
            continue
        raw_tests.append(msg)

    bins: dict[str, dict[str, Any]] = {}
    for msg in raw_tests:
        pkg_id = msg["package_id"]
        pkg = pkgs_by_id[pkg_id]
        target = msg["target"]
        kind = canonical_kind(list(target.get("kind") or []))
        target_name = str(target["name"])
        crate_name = target_name.replace("-", "_")
        prog_id = f"{pkg['name']}:{kind}:{target_name}"
        if prog_id in bins:
            raise ValueError(f"Cargo emitted duplicate test artifact for {prog_id}")
        manifest_dir = str(Path(pkg["manifest_path"]).parent)
        bins[prog_id] = {
            "id": prog_id,
            "package": str(pkg["name"]),
            "kind": kind,
            "target_name": target_name,
            "executable": str(msg["executable"]),
            "manifest_dir": manifest_dir,
            "env": package_cargo_env(
                pkg=pkg,
                crate_name=crate_name,
                kind=kind,
                target_directory=target_directory,
                bin_exes=bin_exes.get(pkg_id, {}),
                out_dir=out_dirs.get(pkg_id),
            ),
        }
    return bins


def assign_shards(
    program_ids: list[str],
    num_shards: int,
    weights: dict[str, float] | None = None,
    default_weight: float = DEFAULT_UNKNOWN_SECS,
    shard_1_extra: float = SHARD_1_EXTRA_SECS,
) -> dict[str, list[str]]:
    """Deterministically partition program_ids across 1..=num_shards using LPT bin packing."""
    if num_shards < 1:
        raise ValueError(f"num_shards must be >= 1, got {num_shards}")
    rec = RECORDED_SECS if weights is None else weights
    loads = [shard_1_extra if i == 0 else 0.0 for i in range(num_shards)]
    buckets: list[list[str]] = [[] for _ in range(num_shards)]

    ordered = sorted(program_ids, key=lambda pid: (-rec.get(pid, default_weight), pid))
    for pid in ordered:
        idx = min(range(num_shards), key=lambda i: (loads[i], i))
        buckets[idx].append(pid)
        loads[idx] += rec.get(pid, default_weight)

    return {str(i + 1): buckets[i] for i in range(num_shards)}


def parse_libtest_summary(lines: list[str]) -> dict[str, Any] | None:
    """Return the parsed counts from the last libtest summary line, if present."""
    for raw in reversed(lines):
        clean = strip_ansi(raw).strip()
        m = TEST_RESULT_RE.match(clean)
        if m:
            return {
                "status": m.group(1),
                "passed": int(m.group(2)),
                "failed": int(m.group(3)),
                "ignored": int(m.group(4)),
                "measured": int(m.group(5)),
                "filtered": int(m.group(6)),
                "reported_secs": float(m.group(7)),
            }
    return None


def parse_doctest_output(
    lines: list[str],
    expected_docs: list[dict[str, str]],
    returncode: int,
) -> list[dict[str, Any]]:
    """Pair `Doc-tests <crate>` headers with `test result:` summaries.

    Cargo runs rustdoc for one crate after the other, so a summary belongs to the header above it.
    rustdoc can print several for one crate (merged and standalone doc-tests); they are added up. A
    header without a summary fails.
    """
    by_crate = {doc["crate_name"]: doc["id"] for doc in expected_docs}
    headers: list[str] = []
    by_header: list[dict[str, Any] | None] = []

    for raw in lines:
        clean = strip_ansi(raw).rstrip("\r\n")
        mh = DOC_TEST_HEADER_RE.match(clean)
        if mh:
            headers.append(mh.group(1))
            by_header.append(None)
            continue
        mr = TEST_RESULT_RE.match(clean.strip())
        if not mr:
            continue
        if not headers:
            raise ValueError("a doc-test summary came before any `Doc-tests` header")
        total = by_header[-1]
        if total is None:
            total = by_header[-1] = {
                "status": "ok",
                "passed": 0,
                "failed": 0,
                "ignored": 0,
                "measured": 0,
                "filtered": 0,
                "secs": 0.0,
            }
        if mr.group(1) != "ok":
            total["status"] = mr.group(1)
        for group, key in enumerate(("passed", "failed", "ignored", "measured", "filtered"), start=2):
            total[key] += int(mr.group(group))
        total["secs"] += float(mr.group(7))

    ran: list[dict[str, Any]] = []
    for crate_name, res in zip(headers, by_header):
        prog_id = by_crate.get(crate_name, f"unknown:doc:{crate_name}")
        if res is not None:
            ok = res["status"] == "ok" and res["failed"] == 0
            ran.append(
                {
                    "id": prog_id,
                    "ok": ok,
                    "returncode": 0 if ok else (returncode or 1),
                    "passed": res["passed"],
                    "failed": res["failed"],
                    "ignored": res["ignored"],
                    "measured": res["measured"],
                    "filtered": res["filtered"],
                    "secs": res["secs"],
                }
            )
        else:
            ran.append(
                {
                    "id": prog_id,
                    "ok": False,
                    "returncode": returncode or 1,
                    "passed": 0,
                    "failed": 0,
                    "ignored": 0,
                    "measured": 0,
                    "filtered": 0,
                    "secs": 0.0,
                }
            )
    return ran


def run_cargo_metadata(workspace: Path) -> dict[str, Any]:
    out = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=workspace,
        text=True,
    )
    return json.loads(out)


def get_rustc_sysroot_lib(workspace: Path) -> str:
    """The directory of the standard library of the host target, which Cargo adds to the search path."""
    try:
        return subprocess.check_output(["rustc", "--print", "target-libdir"], cwd=workspace, text=True).strip()
    except (OSError, subprocess.CalledProcessError):
        return ""


def run_cargo_no_run(workspace: Path, extra_args: list[str]) -> list[dict[str, Any]]:
    """Run `cargo test --no-run --locked --message-format=json-diagnostic-rendered-ansi`."""
    cmd = [
        "cargo",
        "test",
        *extra_args,
        "--no-run",
        "--locked",
        "--message-format=json-diagnostic-rendered-ansi",
    ]
    print(f"+ {' '.join(cmd)}", flush=True)
    proc = subprocess.Popen(
        cmd,
        cwd=workspace,
        stdout=subprocess.PIPE,
        stderr=None,
        text=True,
        errors="replace",
        bufsize=1,
    )
    assert proc.stdout is not None
    messages: list[dict[str, Any]] = []
    damaged = 0
    for line in proc.stdout:
        stripped = line.strip()
        if not stripped:
            continue
        try:
            msg = json.loads(stripped)
        except json.JSONDecodeError:
            if stripped.startswith("{"):
                damaged += 1
            sys.stdout.write(line)
            sys.stdout.flush()
            continue
        if msg.get("reason") == "compiler-message":
            rendered = (msg.get("message") or {}).get("rendered")
            if rendered:
                sys.stderr.write(rendered)
                sys.stderr.flush()
        messages.append(msg)
    rc = proc.wait()
    if rc != 0:
        raise SystemExit(rc)
    if damaged:
        raise SystemExit(f"::error::{damaged} Cargo message(s) could not be read; a program could be missing")
    if not any(m.get("reason") == "build-finished" and m.get("success") is True for m in messages):
        raise SystemExit("::error::Cargo did not report a finished build; the program list may be incomplete")
    return messages


def execute_test_binary(
    entry: dict[str, Any],
    target_directory: str,
    rustc_sysroot_lib: str,
    extra_args: list[str] | None = None,
    record_id: str | None = None,
    min_passed: int = 0,
) -> dict[str, Any]:
    """Run one compiled test binary with Cargo's cwd, env, and arguments."""
    prog_id = record_id or str(entry["id"])
    cmd = [str(entry["executable"]), *(extra_args or [])]
    env = build_runtime_env(
        base_env=dict(os.environ),
        bin_env=dict(entry["env"]),
        target_directory=target_directory,
        rustc_sysroot_lib=rustc_sysroot_lib,
    )
    tmpdir = env.get("CARGO_TARGET_TMPDIR")
    if tmpdir:
        os.makedirs(tmpdir, exist_ok=True)

    args_note = f" {' '.join(extra_args)}" if extra_args else ""
    print(f"\n     Running {prog_id} ({entry['executable']}{args_note})", flush=True)
    start = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        cwd=str(entry["manifest_dir"]),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        bufsize=1,
    )
    assert proc.stdout is not None
    lines: list[str] = []
    for line in proc.stdout:
        sys.stdout.write(line)
        sys.stdout.flush()
        lines.append(line)
    rc = proc.wait()
    elapsed = round(time.monotonic() - start, 2)

    summary = parse_libtest_summary(lines)
    passed = summary["passed"] if summary else 0
    failed = summary["failed"] if summary else 0
    ignored = summary["ignored"] if summary else 0
    measured = summary["measured"] if summary else 0
    filtered = summary["filtered"] if summary else 0
    # Every program here uses Rust's test harness, which prints a summary even for no tests. Without one
    # the program ended early (`std::process::exit(0)` in a test), so tests are missing.
    status_ok = summary is not None and summary["status"] == "ok"
    ok = rc == 0 and failed == 0 and status_ok and passed >= min_passed
    if summary is None:
        print(f"::error::{prog_id} ended without a test summary", file=sys.stderr, flush=True)
    elif rc == 0 and passed < min_passed:
        print(
            f"::error::{prog_id} ran {passed} passed tests, expected at least {min_passed}",
            file=sys.stderr,
            flush=True,
        )

    return {
        "id": prog_id,
        "ok": ok,
        "returncode": rc if rc != 0 else (0 if ok else 1),
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "measured": measured,
        "filtered": filtered,
        "secs": summary["reported_secs"] if summary else elapsed,
    }


def cmd_plan(args: argparse.Namespace) -> int:
    workspace = Path(args.workspace).resolve()
    metadata = run_cargo_metadata(workspace)
    messages = run_cargo_no_run(workspace, ["--workspace"])
    bins = parse_cargo_messages(messages, metadata)
    expected_docs = discover_doctests(metadata)

    missing_special = [
        pid
        for pid in [*DEDICATED_PROGRAMS.keys(), LATENCY_SOURCE_ID]
        if pid not in bins
    ]
    if missing_special:
        print(
            f"::error::Expected Cargo targets not found in workspace build: {missing_special}",
            file=sys.stderr,
        )
        return 1

    unbuilt, gated = unbuilt_test_targets(metadata, bins)
    if unbuilt:
        print(f"::error::Cargo built no test program for: {', '.join(unbuilt)}", file=sys.stderr)
        return 1
    if gated:
        print(f"Not built, needs a feature that is off: {', '.join(gated)}", flush=True)

    shardable_ids = sorted(pid for pid in bins if pid not in DEDICATED_PROGRAMS)
    shards = assign_shards(shardable_ids, args.shards)

    expected_programs = sorted(
        [*bins.keys(), *(doc["id"] for doc in expected_docs), LATENCY_PROGRAM_ID]
    )

    plan = {
        "workspace_root": str(metadata["workspace_root"]),
        "target_directory": str(metadata["target_directory"]),
        "rustc_sysroot_lib": get_rustc_sysroot_lib(workspace),
        "num_shards": args.shards,
        "expected_programs": expected_programs,
        "expected_docs": expected_docs,
        "bins": bins,
        "shards": shards,
    }
    out_path = Path(args.output)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(plan, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    print(
        f"Planned {len(expected_programs)} programs "
        f"({len(bins)} binaries, {len(expected_docs)} doc-tests, 1 latency budget) "
        f"across {args.shards} shards + {len(DEDICATED_PROGRAMS)} dedicated jobs.",
        flush=True,
    )
    for shard_key, pids in shards.items():
        est = sum(RECORDED_SECS.get(p, DEFAULT_UNKNOWN_SECS) for p in pids)
        extra = SHARD_1_EXTRA_SECS if shard_key == "1" else 0.0
        print(
            f"  shard {shard_key}: {len(pids):3d} binaries, est {est + extra:6.1f}s "
            f"({(est + extra) / 60:.1f} min)",
            flush=True,
        )
    return 0


def cmd_run_shard(args: argparse.Namespace) -> int:
    plan = json.loads(Path(args.plan).read_text(encoding="utf-8"))
    shard_key = str(args.shard)
    if shard_key not in plan["shards"]:
        print(f"::error::Unknown shard {shard_key}", file=sys.stderr)
        return 1

    start = time.monotonic()
    ran: list[dict[str, Any]] = []
    target_dir = str(plan["target_directory"])
    sysroot_lib = str(plan.get("rustc_sysroot_lib", ""))
    bins = plan["bins"]

    for prog_id in plan["shards"][shard_key]:
        result = execute_test_binary(bins[prog_id], target_dir, sysroot_lib)
        ran.append(result)

    doctest_ok = True
    expected_docs = plan.get("expected_docs") or []
    if args.shard == 1 and expected_docs:
        workspace = Path(args.workspace).resolve()
        cmd = ["cargo", "test", "--workspace", "--doc", "--locked", "--no-fail-fast"]
        print(f"\n+ {' '.join(cmd)}", flush=True)
        proc = subprocess.Popen(
            cmd,
            cwd=workspace,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            bufsize=1,
        )
        assert proc.stdout is not None
        doc_lines: list[str] = []
        for line in proc.stdout:
            sys.stdout.write(line)
            sys.stdout.flush()
            doc_lines.append(line)
        doc_rc = proc.wait()
        doc_results = parse_doctest_output(doc_lines, expected_docs, doc_rc)
        ran.extend(doc_results)
        expected_doc_ids = {d["id"] for d in expected_docs}
        ran_doc_ids = {r["id"] for r in doc_results}
        if doc_rc != 0 or expected_doc_ids != ran_doc_ids or any(not r["ok"] for r in doc_results):
            doctest_ok = False

    failed_progs = [r["id"] for r in ran if not r["ok"]]
    job_ok = doctest_ok and not failed_progs
    duration = round(time.monotonic() - start, 2)

    report = {
        "name": f"shard-{args.shard}",
        "expected_programs": plan["expected_programs"],
        "job_ok": job_ok,
        "duration_secs": duration,
        "ran": ran,
    }
    report_path = Path(args.report)
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    passed_sum = sum(r["passed"] for r in ran)
    failed_sum = sum(r["failed"] for r in ran)
    ignored_sum = sum(r["ignored"] for r in ran)
    print(
        f"\nShard {args.shard} finished in {duration:.1f}s: "
        f"{len(ran)} programs, {passed_sum} passed, {failed_sum} failed, {ignored_sum} ignored",
        flush=True,
    )
    if failed_progs:
        print(f"::error::Shard {args.shard} failed programs: {', '.join(failed_progs)}", file=sys.stderr)
    return 0 if job_ok else 1


def cmd_run_latency(args: argparse.Namespace) -> int:
    plan = json.loads(Path(args.plan).read_text(encoding="utf-8"))
    bins = plan["bins"]
    if LATENCY_SOURCE_ID not in bins:
        print(f"::error::Missing {LATENCY_SOURCE_ID} in plan", file=sys.stderr)
        return 1

    start = time.monotonic()
    result = execute_test_binary(
        entry=bins[LATENCY_SOURCE_ID],
        target_directory=str(plan["target_directory"]),
        rustc_sysroot_lib=str(plan.get("rustc_sysroot_lib", "")),
        extra_args=["--ignored"],
        record_id=LATENCY_PROGRAM_ID,
        min_passed=1,
    )
    duration = round(time.monotonic() - start, 2)
    report = {
        "name": "mcp-latency",
        "job_ok": result["ok"],
        "duration_secs": duration,
        "ran": [result],
    }
    report_path = Path(args.report)
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0 if result["ok"] else 1


def cmd_run_single(args: argparse.Namespace) -> int:
    workspace = Path(args.workspace).resolve()
    metadata = run_cargo_metadata(workspace)
    messages = run_cargo_no_run(workspace, ["-p", args.package, "--test", args.test])
    bins = parse_cargo_messages(messages, metadata)
    prog_id = f"{args.package}:test:{args.test}"
    if prog_id not in bins:
        print(
            f"::error::Cargo did not emit test binary {prog_id}; got {sorted(bins.keys())}",
            file=sys.stderr,
        )
        return 1

    start = time.monotonic()
    result = execute_test_binary(
        entry=bins[prog_id],
        target_directory=str(metadata["target_directory"]),
        rustc_sysroot_lib=get_rustc_sysroot_lib(workspace),
        min_passed=1,
    )
    duration = round(time.monotonic() - start, 2)
    report = {
        "name": args.name,
        "job_ok": result["ok"],
        "duration_secs": duration,
        "ran": [result],
    }
    report_path = Path(args.report)
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0 if result["ok"] else 1


def verify_reports(
    reports: list[dict[str, Any]],
    num_shards: int,
    job_results: dict[str, str],
) -> tuple[bool, list[str], dict[str, Any]]:
    """Verify upstream job results, shard completeness, and exact 1-to-1 Cargo program coverage."""
    errors: list[str] = []

    for job_name, result in sorted(job_results.items()):
        if result != "success":
            errors.append(f"upstream job '{job_name}' ended with result '{result}' (must be 'success')")

    required_reports = {
        *DEDICATED_PROGRAMS.values(),
        "mcp-latency",
        *(f"shard-{i}" for i in range(1, num_shards + 1)),
    }
    by_name: dict[str, dict[str, Any]] = {}
    for rep in reports:
        name = str(rep.get("name", ""))
        if not name:
            errors.append("found a report with no name")
            continue
        if name in by_name:
            errors.append(f"duplicate report for '{name}'")
            continue
        by_name[name] = rep

    missing_reports = sorted(required_reports - set(by_name.keys()))
    if missing_reports:
        errors.append(f"missing reports: {', '.join(missing_reports)}")

    extra_reports = sorted(set(by_name.keys()) - required_reports)
    if extra_reports:
        errors.append(f"unexpected reports: {', '.join(extra_reports)}")

    # Check expected_programs across shard reports.
    expected_ref: list[str] | None = None
    expected_source: str | None = None
    for i in range(1, num_shards + 1):
        sname = f"shard-{i}"
        rep = by_name.get(sname)
        if not rep:
            continue
        exp = rep.get("expected_programs")
        if not isinstance(exp, list) or not exp:
            errors.append(f"report '{sname}' has no expected_programs list")
            continue
        exp_sorted = sorted(str(x) for x in exp)
        if len(exp_sorted) != len(set(exp_sorted)):
            errors.append(f"report '{sname}' has duplicate entries in expected_programs")
        if expected_ref is None:
            expected_ref = exp_sorted
            expected_source = sname
        elif exp_sorted != expected_ref:
            errors.append(
                f"expected_programs mismatch between '{expected_source}' and '{sname}'"
            )

    if expected_ref is None:
        errors.append("no shard report provided Cargo's expected_programs list")

    # Collect executed programs and detect failures, duplicates, missing, and extra entries.
    seen_in: dict[str, list[str]] = defaultdict(list)
    failed_entries: list[str] = []
    totals = {
        "programs": 0,
        "passed": 0,
        "failed": 0,
        "ignored": 0,
        "measured": 0,
        "filtered": 0,
        "per_report": [],
    }

    for name in sorted(by_name.keys()):
        rep = by_name[name]
        if not rep.get("job_ok", False):
            errors.append(f"report '{name}' marked job_ok=false")
        ran_list = rep.get("ran")
        if not isinstance(ran_list, list):
            errors.append(f"report '{name}' has invalid 'ran' field")
            continue
        rep_passed = 0
        rep_failed = 0
        rep_ignored = 0
        for item in ran_list:
            pid = str(item.get("id", ""))
            seen_in[pid].append(name)
            p = int(item.get("passed", 0))
            f = int(item.get("failed", 0))
            ig = int(item.get("ignored", 0))
            m = int(item.get("measured", 0))
            fl = int(item.get("filtered", 0))
            rep_passed += p
            rep_failed += f
            rep_ignored += ig
            totals["programs"] += 1
            totals["passed"] += p
            totals["failed"] += f
            totals["ignored"] += ig
            totals["measured"] += m
            totals["filtered"] += fl
            if not item.get("ok", False) or int(item.get("returncode", 1)) != 0 or f > 0:
                failed_entries.append(f"{pid} (in {name}, rc={item.get('returncode')}, failed={f})")
        totals["per_report"].append(
            {
                "name": name,
                "programs": len(ran_list),
                "passed": rep_passed,
                "failed": rep_failed,
                "ignored": rep_ignored,
                "duration_secs": float(rep.get("duration_secs", 0.0)),
                "job_ok": bool(rep.get("job_ok", False)),
            }
        )

    if failed_entries:
        errors.append(f"failed programs ({len(failed_entries)}): {', '.join(failed_entries)}")

    duplicates = {pid: locs for pid, locs in seen_in.items() if len(locs) > 1}
    if duplicates:
        desc = ", ".join(f"{pid} ({'+'.join(locs)})" for pid, locs in sorted(duplicates.items()))
        errors.append(f"programs run more than once ({len(duplicates)}): {desc}")

    if expected_ref is not None:
        expected_set = set(expected_ref)
        seen_set = set(seen_in.keys())
        missing = sorted(expected_set - seen_set)
        extra = sorted(seen_set - expected_set)
        if missing:
            errors.append(f"missing programs ({len(missing)}): {', '.join(missing)}")
        if extra:
            errors.append(f"unexpected programs ({len(extra)}): {', '.join(extra)}")
        totals["expected_programs"] = len(expected_set)
    else:
        totals["expected_programs"] = 0

    return (len(errors) == 0), errors, totals


def cmd_verify(args: argparse.Namespace) -> int:
    job_results: dict[str, str] = {}
    for pair in args.job_result or []:
        if "=" not in pair:
            print(f"::error::Invalid --job-result '{pair}' (want name=result)", file=sys.stderr)
            return 1
        k, v = pair.split("=", 1)
        job_results[k] = v

    reports_dir = Path(args.reports_dir)
    reports: list[dict[str, Any]] = []
    if reports_dir.is_dir():
        for path in sorted(reports_dir.rglob("*.json")):
            reports.append(json.loads(path.read_text(encoding="utf-8")))

    ok, errors, totals = verify_reports(reports, args.shards, job_results)

    lines = [
        "Server test summary:",
        f"  Expected programs (Cargo): {totals['expected_programs']}",
        f"  Executed programs:         {totals['programs']}",
        f"  Tests passed:              {totals['passed']}",
        f"  Tests failed:              {totals['failed']}",
        f"  Tests ignored:             {totals['ignored']}",
        "",
        "  Report         Status  Programs  Passed  Failed  Ignored  Duration",
    ]
    for row in totals["per_report"]:
        status = "ok" if row["job_ok"] else "FAIL"
        lines.append(
            f"  {row['name']:<14} {status:<6}  {row['programs']:>8}  {row['passed']:>6}  "
            f"{row['failed']:>6}  {row['ignored']:>7}  {row['duration_secs']:>7.1f}s"
        )
    print("\n".join(lines), flush=True)

    summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary_path:
        md = [
            "### Server test coverage",
            "",
            "| Report | Status | Programs | Passed | Failed | Ignored | Duration |",
            "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        for row in totals["per_report"]:
            status = "ok" if row["job_ok"] else "FAIL"
            md.append(
                f"| `{row['name']}` | {status} | {row['programs']} | {row['passed']} | "
                f"{row['failed']} | {row['ignored']} | {row['duration_secs']:.1f}s |"
            )
        md.append(
            f"| **Total** | **{'ok' if ok else 'FAIL'}** | "
            f"**{totals['programs']} / {totals['expected_programs']}** | "
            f"**{totals['passed']}** | **{totals['failed']}** | **{totals['ignored']}** | |"
        )
        with open(summary_path, "a", encoding="utf-8") as fh:
            fh.write("\n".join(md) + "\n")

    if not ok:
        for err in errors:
            print(f"::error::{err}", file=sys.stderr, flush=True)
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_plan = sub.add_parser("plan", help="Compile workspace tests and build shard plan")
    p_plan.add_argument("--workspace", default=".")
    p_plan.add_argument("--shards", type=int, default=4)
    p_plan.add_argument("--output", required=True)
    p_plan.set_defaults(func=cmd_plan)

    p_run = sub.add_parser("run-shard", help="Execute one shard from a plan")
    p_run.add_argument("--plan", required=True)
    p_run.add_argument("--shard", type=int, required=True)
    p_run.add_argument("--workspace", default=".")
    p_run.add_argument("--report", required=True)
    p_run.set_defaults(func=cmd_run_shard)

    p_lat = sub.add_parser("run-latency", help="Run the ignored MCP latency budget alone")
    p_lat.add_argument("--plan", required=True)
    p_lat.add_argument("--report", required=True)
    p_lat.set_defaults(func=cmd_run_latency)

    p_single = sub.add_parser("run-single", help="Compile and run one dedicated test target")
    p_single.add_argument("--package", required=True)
    p_single.add_argument("--test", required=True)
    p_single.add_argument("--name", required=True)
    p_single.add_argument("--workspace", default=".")
    p_single.add_argument("--report", required=True)
    p_single.set_defaults(func=cmd_run_single)

    p_verify = sub.add_parser("verify", help="Verify shard reports and upstream job outcomes")
    p_verify.add_argument("--reports-dir", required=True)
    p_verify.add_argument("--shards", type=int, default=4)
    p_verify.add_argument("--job-result", action="append", default=[])
    p_verify.set_defaults(func=cmd_verify)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    sys.exit(main())
