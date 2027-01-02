#!/usr/bin/env python3
"""Typed Stage-1 CI planner and gate verifier for `.github/workflows/ci.yml`.

Implements `GEN-043g` (typed JSON workflow plan bound via
`# ci-plan: ci/ci_plan.py::CiPlan`) and strict matrix-leg verification for
`ci-success` (including hosted `macos-latest` runner-capacity cancellation
handling while catching real macOS failures masked by job-level
`continue-on-error`).

Pure Python stdlib; zero third-party runtime dependencies.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import os
import subprocess
import tomllib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Literal, TypedDict, cast

REQUIRED_BASE_JOBS: tuple[str, ...] = (
    "plan",
    "fmt",
    "clippy",
)

# Base jobs that build or test the product (GEN-047). Like the matrix jobs
# below, they run only when `builds_product` holds.
PRODUCT_BASE_JOBS: tuple[str, ...] = (
    "test",
    "windows-installer",
)

LEG_PASSED_STEP = "Mark leg passed"
MACOS_HOSTED_OS = "macos-latest"
TRUSTED_NON_PR_EVENTS: frozenset[str] = frozenset({"push", "merge_group", "workflow_dispatch"})
PRODUCT_BUILD_EVENTS: frozenset[str] = frozenset({"schedule", "workflow_dispatch"})


class JobConclusion(Enum):
    """Normalized GitHub Actions job/step conclusion."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    TIMED_OUT = "timed_out"
    ACTION_REQUIRED = "action_required"
    NEUTRAL = "neutral"
    STALE = "stale"
    MISSING = "missing"
    OTHER = "other"


_STEP_FAILURE_CONCLUSIONS: frozenset[JobConclusion] = frozenset(
    {
        JobConclusion.FAILURE,
        JobConclusion.TIMED_OUT,
        JobConclusion.CANCELLED,
        JobConclusion.ACTION_REQUIRED,
    }
)


@dataclass(frozen=True)
class MatrixExpectation:
    """Expected OS legs for one matrix job in `.github/workflows/ci.yml`."""

    job_name: str
    os_names: tuple[str, ...]


MATRIX_EXPECTATIONS: tuple[MatrixExpectation, ...] = (
    MatrixExpectation(job_name="kernal-api", os_names=("windows-latest", "macos-latest")),
    MatrixExpectation(
        job_name="desktop-app",
        os_names=("ubuntu-latest", "windows-latest", "macos-latest"),
    ),
)


@dataclass(frozen=True)
class OutputEntry:
    """Single `key=value` entry written to `GITHUB_OUTPUT`."""

    key: str
    value: str


class _SerializedPlan(TypedDict):
    try_signing: bool
    run_windows_release: bool
    version: str
    release_tag: str


def parse_conclusion(raw: str | None) -> JobConclusion:
    """Parse a raw GitHub Actions conclusion string into a typed `JobConclusion`."""
    if not raw:
        return JobConclusion.MISSING
    normalized = raw.strip().lower()
    mapping: dict[str, JobConclusion] = {
        "success": JobConclusion.SUCCESS,
        "failure": JobConclusion.FAILURE,
        "cancelled": JobConclusion.CANCELLED,
        "skipped": JobConclusion.SKIPPED,
        "timed_out": JobConclusion.TIMED_OUT,
        "action_required": JobConclusion.ACTION_REQUIRED,
        "neutral": JobConclusion.NEUTRAL,
        "stale": JobConclusion.STALE,
    }
    return mapping.get(normalized, JobConclusion.OTHER)


def format_conclusion(conclusion: JobConclusion) -> str:  # pyrighter: edge
    """Edge-only serializer converting `JobConclusion` to its wire label."""
    return conclusion.value


@dataclass(frozen=True)
class CiPlanInput:
    """Raw GitHub Actions event context read once by the Stage-1 `plan` job."""

    event_name: str
    ref: str
    ref_name: str
    repository: str
    pr_head_repo: str
    forge_pool_labels: str
    cargo_version: str


@dataclass(frozen=True)
class CiPlan:
    """Typed CI plan serialized as JSON by the `plan` job (`# ci-plan:`).

    Every field here is consumed by at least one downstream job in `ci.yml`.
    """

    try_signing: bool
    run_windows_release: bool
    version: str
    release_tag: str


@dataclass(frozen=True)
class ComputedPlan:
    """Full Stage-1 decision: the downstream `CiPlan` plus planner-local pool flag."""

    plan: CiPlan
    use_pool: bool


@dataclass(frozen=True)
class JobStep:
    """One step entry reported by the GitHub Actions run-attempt jobs API."""

    name: str
    conclusion: JobConclusion


@dataclass(frozen=True)
class ApiJob:
    """One job entry reported by the GitHub Actions run-attempt jobs API."""

    name: str
    conclusion: JobConclusion
    runner_name: str
    steps: tuple[JobStep, ...]


@dataclass(frozen=True)
class LegVerdict:
    """Verification verdict for one expected matrix leg."""

    job_name: str
    os_name: str
    passed: bool
    capacity_cancelled: bool
    detail: str


@dataclass(frozen=True)
class GateDecision:
    """Overall `ci-success` verdict across base jobs and matrix legs."""

    passed: bool
    failures: tuple[str, ...]
    warnings: tuple[str, ...]
    leg_verdicts: tuple[LegVerdict, ...]


def is_trusted_event(event_name: str, repository: str, pr_head_repo: str) -> bool:
    """Return True when the triggering event is safe to run on self-hosted pool runners."""
    if event_name in TRUSTED_NON_PR_EVENTS:
        return True
    if event_name == "pull_request":
        return bool(repository) and pr_head_repo == repository
    return False


def builds_product(event_name: str, ref: str) -> bool:
    """Whether this run builds the product. Mirrors the job `if:` guards in `ci.yml`."""
    return event_name in PRODUCT_BUILD_EVENTS or ref.startswith("refs/tags/")


def compute_ci_plan(inp: CiPlanInput) -> ComputedPlan:
    """Compute the deterministic Stage-1 CI plan from workflow context."""
    is_push = inp.event_name == "push"
    is_version_tag_push = is_push and inp.ref.startswith("refs/tags/v")
    version = inp.ref_name.removeprefix("v") if is_version_tag_push else inp.cargo_version
    release_tag = inp.ref_name if is_version_tag_push else ""
    use_pool = bool(inp.forge_pool_labels.strip()) and is_trusted_event(
        inp.event_name, inp.repository, inp.pr_head_repo
    )
    return ComputedPlan(
        plan=CiPlan(
            try_signing=is_push,
            run_windows_release=is_version_tag_push,
            version=version,
            release_tag=release_tag,
        ),
        use_pool=use_pool,
    )


def serialize_plan_json(plan: CiPlan) -> str:  # pyrighter: edge
    """Serialize `CiPlan` into compact deterministic JSON for `GITHUB_OUTPUT`."""
    payload: _SerializedPlan = {
        "try_signing": plan.try_signing,
        "run_windows_release": plan.run_windows_release,
        "version": plan.version,
        "release_tag": plan.release_tag,
    }
    return json.dumps(payload, separators=(",", ":"), sort_keys=True)


def parse_cargo_version(cargo_toml: Path) -> str:  # pyrighter: edge
    """Read `[package].version` from `Cargo.toml` using stdlib `tomllib`."""
    raw = cargo_toml.read_bytes()
    parsed = tomllib.loads(raw.decode("utf-8"))
    package = parsed.get("package")
    if not isinstance(package, dict):
        raise ValueError(f"{cargo_toml}: missing [package] table")
    pkg_map = cast(dict[str, object], package)
    version = pkg_map.get("version")
    if not isinstance(version, str) or not version.strip():
        raise ValueError(f"{cargo_toml}: missing string [package].version")
    return version.strip()


def evaluate_leg(
    job_name: str,
    os_name: str,
    job: ApiJob | None,
    *,
    required_marker_step: str = LEG_PASSED_STEP,
) -> LegVerdict:
    """Verify one matrix leg strictly, exempting only hosted macOS capacity cancellations.

    Crucially, even when `job.conclusion` is `SUCCESS` (which GitHub Actions emits
    when job-level `continue-on-error: true` masks a step failure), we inspect the
    recorded steps and require:
      1. No step concluded with failure, timeout, cancellation, or action_required.
      2. The terminal `required_marker_step` ran and concluded `SUCCESS`.
    """
    full_name = f"{job_name} ({os_name})"
    if job is None:
        return LegVerdict(
            job_name=job_name,
            os_name=os_name,
            passed=False,
            capacity_cancelled=False,
            detail=f"{full_name}: missing from run attempt jobs API",
        )

    runner_display = job.runner_name if job.runner_name else "<none>"
    if (
        os_name == MACOS_HOSTED_OS
        and job.conclusion is JobConclusion.CANCELLED
        and not job.runner_name.strip()
        and len(job.steps) == 0
    ):
        return LegVerdict(
            job_name=job_name,
            os_name=os_name,
            passed=True,
            capacity_cancelled=True,
            detail=(
                f"{full_name} was cancelled before any hosted runner picked it up "
                "(runner capacity); not blocking."
            ),
        )

    if job.conclusion is not JobConclusion.SUCCESS:
        return LegVerdict(
            job_name=job_name,
            os_name=os_name,
            passed=False,
            capacity_cancelled=False,
            detail=(
                f"{full_name}: conclusion={format_conclusion(job.conclusion)} "
                f"runner={runner_display}"
            ),
        )

    failed_steps = [
        f"{step.name}={format_conclusion(step.conclusion)}"
        for step in job.steps
        if step.conclusion in _STEP_FAILURE_CONCLUSIONS
    ]
    if failed_steps:
        return LegVerdict(
            job_name=job_name,
            os_name=os_name,
            passed=False,
            capacity_cancelled=False,
            detail=(
                f"{full_name}: job masked step failure(s) via continue-on-error: "
                + ", ".join(failed_steps)
            ),
        )

    marker_matches = [step for step in job.steps if step.name == required_marker_step]
    if not marker_matches or marker_matches[-1].conclusion is not JobConclusion.SUCCESS:
        marker_state = (
            format_conclusion(marker_matches[-1].conclusion) if marker_matches else "missing"
        )
        return LegVerdict(
            job_name=job_name,
            os_name=os_name,
            passed=False,
            capacity_cancelled=False,
            detail=(
                f"{full_name}: terminal step '{required_marker_step}' was "
                f"{marker_state} (real failure masked by continue-on-error)"
            ),
        )

    return LegVerdict(
        job_name=job_name,
        os_name=os_name,
        passed=True,
        capacity_cancelled=False,
        detail=f"{full_name}: conclusion=success runner={runner_display}",
    )


def evaluate_gate(
    needs_results: Mapping[str, JobConclusion],
    api_jobs: Sequence[ApiJob],
    *,
    product_builds: bool,
    required_base_jobs: Sequence[str] = REQUIRED_BASE_JOBS,
    product_base_jobs: Sequence[str] = PRODUCT_BASE_JOBS,
    matrix_expectations: Sequence[MatrixExpectation] = MATRIX_EXPECTATIONS,
    required_marker_step: str = LEG_PASSED_STEP,
) -> GateDecision:
    """Evaluate the full `ci-success` gate across base jobs and every matrix leg.

    Without `product_builds`, every build job must be skipped: any other result
    means its guard and this gate disagree.
    """
    failures: list[str] = []
    warnings: list[str] = []
    verdicts: list[LegVerdict] = []

    required = [*required_base_jobs, *(product_base_jobs if product_builds else ())]
    for job_id in required:
        result = needs_results.get(job_id, JobConclusion.MISSING)
        if result is not JobConclusion.SUCCESS:
            failures.append(f"{job_id}: result={format_conclusion(result)}")

    if not product_builds:
        for job_id in (*product_base_jobs, *(e.job_name for e in matrix_expectations)):
            result = needs_results.get(job_id, JobConclusion.MISSING)
            if result is not JobConclusion.SKIPPED:
                failures.append(f"{job_id}: result={format_conclusion(result)}, expected skipped")
        return GateDecision(
            passed=len(failures) == 0,
            failures=tuple(failures),
            warnings=(),
            leg_verdicts=(),
        )

    # Keep the latest job record per display name if GitHub lists retries.
    by_name: dict[str, ApiJob] = {}
    for api_job in api_jobs:
        by_name[api_job.name] = api_job

    for expectation in matrix_expectations:
        agg = needs_results.get(expectation.job_name, JobConclusion.MISSING)
        if agg is JobConclusion.SKIPPED:
            failures.append(f"{expectation.job_name}: aggregate result=skipped")
            continue
        for os_name in expectation.os_names:
            display = f"{expectation.job_name} ({os_name})"
            verdict = evaluate_leg(
                expectation.job_name,
                os_name,
                by_name.get(display),
                required_marker_step=required_marker_step,
            )
            verdicts.append(verdict)
            if verdict.capacity_cancelled:
                warnings.append(verdict.detail)
            elif not verdict.passed:
                failures.append(verdict.detail)

    return GateDecision(
        passed=len(failures) == 0,
        failures=tuple(failures),
        warnings=tuple(warnings),
        leg_verdicts=tuple(verdicts),
    )


def parse_needs_json(raw_json: str) -> dict[str, JobConclusion]:  # pyrighter: edge
    """Parse `${{ toJSON(needs) }}` into `{job_id: JobConclusion}`."""
    loaded: object = json.loads(raw_json)
    if not isinstance(loaded, dict):
        raise ValueError("NEEDS_JSON must be a JSON object")
    out: dict[str, JobConclusion] = {}
    for key, value in cast(dict[object, object], loaded).items():
        if not isinstance(key, str):
            continue
        if isinstance(value, dict):
            result_raw = cast(dict[str, object], value).get("result")
            out[key] = parse_conclusion(result_raw if isinstance(result_raw, str) else None)
        else:
            out[key] = JobConclusion.MISSING
    return out


def parse_api_job_object(raw: object) -> ApiJob | None:  # pyrighter: edge
    """Parse one job JSON object from the GitHub Actions jobs API."""
    if not isinstance(raw, dict):
        return None
    obj = cast(dict[str, object], raw)
    name = obj.get("name")
    if not isinstance(name, str) or not name:
        return None
    conclusion_raw = obj.get("conclusion")
    runner_raw = obj.get("runner_name")
    steps_raw = obj.get("steps")
    parsed_steps: list[JobStep] = []
    if isinstance(steps_raw, list):
        for item in cast(list[object], steps_raw):
            if not isinstance(item, dict):
                continue
            step_obj = cast(dict[str, object], item)
            step_name = step_obj.get("name")
            step_conclusion = step_obj.get("conclusion")
            if isinstance(step_name, str):
                parsed_steps.append(
                    JobStep(
                        name=step_name,
                        conclusion=parse_conclusion(
                            step_conclusion if isinstance(step_conclusion, str) else None
                        ),
                    )
                )
    return ApiJob(
        name=name,
        conclusion=parse_conclusion(conclusion_raw if isinstance(conclusion_raw, str) else None),
        runner_name=runner_raw if isinstance(runner_raw, str) else "",
        steps=tuple(parsed_steps),
    )


def parse_api_jobs_payload(text: str) -> tuple[ApiJob, ...]:  # pyrighter: edge
    """Parse either a single `{jobs: [...]}` / `[...]` JSON payload or NDJSON lines."""
    stripped = text.strip()
    if not stripped:
        return ()
    try:
        loaded: object = json.loads(stripped)
    except json.JSONDecodeError:
        jobs: list[ApiJob] = []
        for line in stripped.splitlines():
            line_stripped = line.strip()
            if not line_stripped:
                continue
            item: object = json.loads(line_stripped)
            parsed = parse_api_job_object(item)
            if parsed is not None:
                jobs.append(parsed)
        return tuple(jobs)

    if isinstance(loaded, dict):
        loaded_map = cast(dict[str, object], loaded)
        raw_jobs = loaded_map.get("jobs")
        if isinstance(raw_jobs, list):
            return tuple(
                job
                for item in cast(list[object], raw_jobs)
                if (job := parse_api_job_object(item)) is not None
            )
        single = parse_api_job_object(cast(object, loaded_map))
        return (single,) if single is not None else ()
    if isinstance(loaded, list):
        return tuple(
            job
            for item in cast(list[object], loaded)
            if (job := parse_api_job_object(item)) is not None
        )
    return ()


def fetch_attempt_jobs(repository: str, run_id: str, run_attempt: str) -> tuple[ApiJob, ...]:
    """Query the GitHub Actions run-attempt jobs API via `gh api --paginate`."""
    endpoint = f"repos/{repository}/actions/runs/{run_id}/attempts/{run_attempt}/jobs?per_page=100"
    jq_filter = ".jobs[] | {name, conclusion, runner_name, steps: [.steps[]? | {name, conclusion}]}"
    proc = subprocess.run(
        ["gh", "api", "--paginate", endpoint, "--jq", jq_filter],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    return parse_api_jobs_payload(proc.stdout)


def _write_github_output(path: Path, entries: Sequence[OutputEntry]) -> None:
    with path.open("a", encoding="utf-8") as fh:
        for entry in entries:
            _ = fh.write(f"{entry.key}={entry.value}\n")


@dataclass(frozen=True)
class PlanCliArgs:
    command: Literal["plan"]
    cargo_toml: Path
    github_output: Path | None


@dataclass(frozen=True)
class VerifyGateCliArgs:
    command: Literal["verify-gate"]
    jobs_json: Path | None
    needs_json: str | None


CliArgs = PlanCliArgs | VerifyGateCliArgs


def _parse_cli(argv: Sequence[str] | None) -> CliArgs:
    parser = argparse.ArgumentParser(description="Typed CI planner and gate verifier.")
    sub = parser.add_subparsers(dest="command", required=True)

    plan_p = sub.add_parser("plan", help="Compute and emit the Stage-1 JSON CI plan.")
    _ = plan_p.add_argument("--cargo-toml", type=Path, default=Path("Cargo.toml"))
    _ = plan_p.add_argument("--github-output", type=Path, default=None)

    verify_p = sub.add_parser("verify-gate", help="Verify ci-success across base and matrix jobs.")
    _ = verify_p.add_argument("--jobs-json", type=Path, default=None)
    _ = verify_p.add_argument("--needs-json", type=str, default=None)

    ns = parser.parse_args(list(argv) if argv is not None else None)
    command = cast(str, ns.command)
    if command == "plan":
        return PlanCliArgs(
            command="plan",
            cargo_toml=cast(Path, ns.cargo_toml),
            github_output=cast(Path | None, ns.github_output),
        )
    return VerifyGateCliArgs(
        command="verify-gate",
        jobs_json=cast(Path | None, ns.jobs_json),
        needs_json=cast(str | None, ns.needs_json),
    )


def _cmd_plan(args: PlanCliArgs) -> int:
    cargo_version = parse_cargo_version(args.cargo_toml)
    inp = CiPlanInput(
        event_name=os.environ.get("EVENT_NAME", ""),
        ref=os.environ.get("GITHUB_REF_FULL", ""),
        ref_name=os.environ.get("GITHUB_REF_SHORT", ""),
        repository=os.environ.get("GITHUB_REPOSITORY_NAME", ""),
        pr_head_repo=os.environ.get("PR_HEAD_REPO", ""),
        forge_pool_labels=os.environ.get("FORGE_POOL_LABELS", ""),
        cargo_version=cargo_version,
    )
    computed = compute_ci_plan(inp)
    plan_json = serialize_plan_json(computed.plan)
    use_pool_str = "true" if computed.use_pool else "false"
    print(f"plan={plan_json}")
    print(f"use_pool={use_pool_str}")
    if args.github_output is not None:
        _write_github_output(
            args.github_output,
            (
                OutputEntry(key="plan", value=plan_json),
                OutputEntry(key="use_pool", value=use_pool_str),
            ),
        )
    return 0


def _cmd_verify_gate(args: VerifyGateCliArgs) -> int:
    raw_needs = args.needs_json if args.needs_json is not None else os.environ.get("NEEDS_JSON", "")
    needs_results = parse_needs_json(raw_needs)
    for job_id, conclusion in sorted(needs_results.items()):
        print(f"{job_id}: {format_conclusion(conclusion)}")

    product_builds = builds_product(
        os.environ["GITHUB_EVENT_NAME"], os.environ.get("GITHUB_REF", "")
    )
    if not product_builds:
        api_jobs: tuple[ApiJob, ...] = ()
    elif args.jobs_json is not None:
        api_jobs = parse_api_jobs_payload(args.jobs_json.read_text(encoding="utf-8"))
    else:
        repo = os.environ["GITHUB_REPOSITORY"]
        run_id = os.environ["GITHUB_RUN_ID"]
        run_attempt = os.environ.get("GITHUB_RUN_ATTEMPT", "1")
        api_jobs = fetch_attempt_jobs(repo, run_id, run_attempt)

    decision = evaluate_gate(needs_results, api_jobs, product_builds=product_builds)
    for verdict in decision.leg_verdicts:
        print(verdict.detail)
    for warning in decision.warnings:
        print(f"::warning::{warning}")
    if not decision.passed:
        for failure in decision.failures:
            print(f"::error::{failure}")
        print("::error::One or more required jobs failed")
        return 1
    print("All required jobs succeeded.")
    return 0


def main(argv: Sequence[str] | None = None) -> int:
    parsed = _parse_cli(argv)
    if parsed.command == "plan":
        return _cmd_plan(parsed)
    return _cmd_verify_gate(parsed)


if __name__ == "__main__":
    raise SystemExit(main())
