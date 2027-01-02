"""Unit tests for `ci/ci_plan.py` (GEN-043g planner and macOS capacity-cancel leg check)."""

# pyright: strict

from __future__ import annotations

import json
from pathlib import Path

import ci_plan
import pytest


def _step(name: str, conclusion: ci_plan.JobConclusion) -> ci_plan.JobStep:
    return ci_plan.JobStep(name=name, conclusion=conclusion)


def _ok_steps() -> tuple[ci_plan.JobStep, ...]:
    return (
        _step("Run actions/checkout@v4", ci_plan.JobConclusion.SUCCESS),
        _step("test", ci_plan.JobConclusion.SUCCESS),
        _step(ci_plan.LEG_PASSED_STEP, ci_plan.JobConclusion.SUCCESS),
    )


def _all_green_needs() -> dict[str, ci_plan.JobConclusion]:
    return {
        "plan": ci_plan.JobConclusion.SUCCESS,
        "fmt": ci_plan.JobConclusion.SUCCESS,
        "clippy": ci_plan.JobConclusion.SUCCESS,
        "test": ci_plan.JobConclusion.SUCCESS,
        "kernal-api": ci_plan.JobConclusion.SUCCESS,
        "desktop-app": ci_plan.JobConclusion.SUCCESS,
        "windows-installer": ci_plan.JobConclusion.SUCCESS,
    }


def _all_green_api_jobs() -> list[ci_plan.ApiJob]:
    return [
        ci_plan.ApiJob(
            name="kernal-api (windows-latest)",
            conclusion=ci_plan.JobConclusion.SUCCESS,
            runner_name="GitHub Actions 1",
            steps=_ok_steps(),
        ),
        ci_plan.ApiJob(
            name="kernal-api (macos-latest)",
            conclusion=ci_plan.JobConclusion.SUCCESS,
            runner_name="GitHub Actions 2",
            steps=_ok_steps(),
        ),
        ci_plan.ApiJob(
            name="desktop-app (ubuntu-latest)",
            conclusion=ci_plan.JobConclusion.SUCCESS,
            runner_name="GitHub Actions 3",
            steps=_ok_steps(),
        ),
        ci_plan.ApiJob(
            name="desktop-app (windows-latest)",
            conclusion=ci_plan.JobConclusion.SUCCESS,
            runner_name="GitHub Actions 4",
            steps=_ok_steps(),
        ),
        ci_plan.ApiJob(
            name="desktop-app (macos-latest)",
            conclusion=ci_plan.JobConclusion.SUCCESS,
            runner_name="GitHub Actions 5",
            steps=_ok_steps(),
        ),
    ]


def test_compute_plan_for_dev_push_uses_cargo_version_and_signs() -> None:
    computed = ci_plan.compute_ci_plan(
        ci_plan.CiPlanInput(
            event_name="push",
            ref="refs/heads/dev",
            ref_name="dev",
            repository="talos-hq/talos-vox",
            pr_head_repo="",
            forge_pool_labels='["self-hosted","forge-pool"]',
            cargo_version="1.1.1",
        )
    )
    assert computed.use_pool is True
    assert computed.plan == ci_plan.CiPlan(
        try_signing=True,
        run_windows_release=False,
        version="1.1.1",
        release_tag="",
    )


def test_compute_plan_for_version_tag_push_enables_windows_release() -> None:
    computed = ci_plan.compute_ci_plan(
        ci_plan.CiPlanInput(
            event_name="push",
            ref="refs/tags/v1.2.3-rc1",
            ref_name="v1.2.3-rc1",
            repository="talos-hq/talos-vox",
            pr_head_repo="",
            forge_pool_labels="",
            cargo_version="1.1.1",
        )
    )
    assert computed.use_pool is False
    assert computed.plan == ci_plan.CiPlan(
        try_signing=True,
        run_windows_release=True,
        version="1.2.3-rc1",
        release_tag="v1.2.3-rc1",
    )


@pytest.mark.parametrize(
    ("event_name", "pr_head_repo", "expected_pool"),
    [
        ("pull_request", "talos-hq/talos-vox", True),
        ("pull_request", "external-fork/talos-vox", False),
        ("pull_request", "", False),
        ("merge_group", "", True),
        ("workflow_dispatch", "", True),
        ("schedule", "", False),
    ],
)
def test_pool_trust_policy(event_name: str, pr_head_repo: str, expected_pool: bool) -> None:
    computed = ci_plan.compute_ci_plan(
        ci_plan.CiPlanInput(
            event_name=event_name,
            ref="refs/pull/42/merge",
            ref_name="42/merge",
            repository="talos-hq/talos-vox",
            pr_head_repo=pr_head_repo,
            forge_pool_labels='["self-hosted","forge-pool"]',
            cargo_version="1.1.1",
        )
    )
    assert computed.use_pool is expected_pool
    assert computed.plan.try_signing is False
    assert computed.plan.run_windows_release is False


def test_gate_passes_when_all_jobs_and_matrix_legs_succeed() -> None:
    decision = ci_plan.evaluate_gate(_all_green_needs(), _all_green_api_jobs(), product_builds=True)
    assert decision.passed is True
    assert decision.failures == ()
    assert decision.warnings == ()


def test_gate_allows_hosted_macos_capacity_cancellation_with_warning() -> None:
    needs = _all_green_needs()
    needs["kernal-api"] = ci_plan.JobConclusion.CANCELLED
    jobs = _all_green_api_jobs()
    jobs[1] = ci_plan.ApiJob(
        name="kernal-api (macos-latest)",
        conclusion=ci_plan.JobConclusion.CANCELLED,
        runner_name="",
        steps=(),
    )
    decision = ci_plan.evaluate_gate(needs, jobs, product_builds=True)
    assert decision.passed is True
    assert decision.failures == ()
    assert len(decision.warnings) == 1
    assert "kernal-api (macos-latest)" in decision.warnings[0]


def test_gate_fails_when_macos_was_cancelled_after_runner_assignment() -> None:
    needs = _all_green_needs()
    needs["kernal-api"] = ci_plan.JobConclusion.CANCELLED
    jobs = _all_green_api_jobs()
    jobs[1] = ci_plan.ApiJob(
        name="kernal-api (macos-latest)",
        conclusion=ci_plan.JobConclusion.CANCELLED,
        runner_name="GitHub Actions 1000051337",
        steps=(_step("Run actions/checkout@v4", ci_plan.JobConclusion.SUCCESS),),
    )
    decision = ci_plan.evaluate_gate(needs, jobs, product_builds=True)
    assert decision.passed is False
    assert any("kernal-api (macos-latest)" in msg for msg in decision.failures)


def test_gate_catches_real_macos_failure_masked_by_continue_on_error() -> None:
    # Job-level continue-on-error masks aggregate needs.kernal-api.result AND
    # job.conclusion to 'success', but the failing step fails and the terminal
    # marker step is skipped. ci-success must STILL fail closed!
    jobs = _all_green_api_jobs()
    jobs[1] = ci_plan.ApiJob(
        name="kernal-api (macos-latest)",
        conclusion=ci_plan.JobConclusion.SUCCESS,
        runner_name="GitHub Actions 1000051337",
        steps=(
            _step("Run actions/checkout@v4", ci_plan.JobConclusion.SUCCESS),
            _step("check with kernal-api audio", ci_plan.JobConclusion.FAILURE),
            _step(ci_plan.LEG_PASSED_STEP, ci_plan.JobConclusion.SKIPPED),
        ),
    )
    decision = ci_plan.evaluate_gate(_all_green_needs(), jobs, product_builds=True)
    assert decision.passed is False
    assert any("kernal-api (macos-latest)" in msg for msg in decision.failures)


def test_gate_catches_macos_masked_failure_even_when_only_marker_step_skipped() -> None:
    # Defense in depth: even if every step's conclusion were normalized,
    # skipping or omitting the terminal marker step still fails closed.
    jobs = _all_green_api_jobs()
    jobs[4] = ci_plan.ApiJob(
        name="desktop-app (macos-latest)",
        conclusion=ci_plan.JobConclusion.SUCCESS,
        runner_name="GitHub Actions 1000051337",
        steps=(
            _step("Run actions/checkout@v4", ci_plan.JobConclusion.SUCCESS),
            _step(ci_plan.LEG_PASSED_STEP, ci_plan.JobConclusion.SKIPPED),
        ),
    )
    decision = ci_plan.evaluate_gate(_all_green_needs(), jobs, product_builds=True)
    assert decision.passed is False
    assert any("desktop-app (macos-latest)" in msg for msg in decision.failures)


@pytest.mark.parametrize(
    ("matrix_job", "os_name", "idx"),
    [
        ("kernal-api", "windows-latest", 0),
        ("desktop-app", "ubuntu-latest", 2),
        ("desktop-app", "windows-latest", 3),
    ],
)
def test_gate_never_exempts_non_macos_capacity_cancellation(
    matrix_job: str, os_name: str, idx: int
) -> None:
    needs = _all_green_needs()
    needs[matrix_job] = ci_plan.JobConclusion.CANCELLED
    jobs = _all_green_api_jobs()
    jobs[idx] = ci_plan.ApiJob(
        name=f"{matrix_job} ({os_name})",
        conclusion=ci_plan.JobConclusion.CANCELLED,
        runner_name="",
        steps=(),
    )
    decision = ci_plan.evaluate_gate(needs, jobs, product_builds=True)
    assert decision.passed is False
    assert any(f"{matrix_job} ({os_name})" in msg for msg in decision.failures)


def _pull_request_needs() -> dict[str, ci_plan.JobConclusion]:
    needs = _all_green_needs()
    for job in ("test", "kernal-api", "desktop-app", "windows-installer"):
        needs[job] = ci_plan.JobConclusion.SKIPPED
    return needs


@pytest.mark.parametrize(
    ("event_name", "ref", "expected"),
    [
        ("pull_request", "refs/pull/42/merge", False),
        ("merge_group", "refs/heads/gh-readonly-queue/dev/pr-42", False),
        ("push", "refs/heads/dev", False),
        ("push", "refs/tags/v1.2.3", True),
        ("schedule", "refs/heads/dev", True),
        ("workflow_dispatch", "refs/heads/dev", True),
    ],
)
def test_product_builds_run_only_nightly_on_demand_or_for_a_tag(
    event_name: str, ref: str, expected: bool
) -> None:
    assert ci_plan.builds_product(event_name, ref) is expected


def test_gate_accepts_skipped_builds_only_where_they_are_expected() -> None:
    needs = _pull_request_needs()
    assert ci_plan.evaluate_gate(needs, (), product_builds=False).passed is True
    assert ci_plan.evaluate_gate(needs, (), product_builds=True).passed is False


@pytest.mark.parametrize("job", ["plan", "fmt", "clippy"])
def test_gate_still_requires_lint_on_a_pull_request(job: str) -> None:
    needs = _pull_request_needs()
    needs[job] = ci_plan.JobConclusion.SKIPPED
    assert ci_plan.evaluate_gate(needs, (), product_builds=False).passed is False


def test_gate_fails_when_a_build_job_runs_on_a_pull_request() -> None:
    needs = _pull_request_needs()
    needs["test"] = ci_plan.JobConclusion.FAILURE
    assert ci_plan.evaluate_gate(needs, (), product_builds=False).passed is False


def test_gate_fails_on_missing_leg_or_failed_base_job() -> None:
    needs = _all_green_needs()
    needs["clippy"] = ci_plan.JobConclusion.FAILURE
    decision = ci_plan.evaluate_gate(needs, _all_green_api_jobs()[:-1], product_builds=True)
    assert decision.passed is False
    assert any("clippy" in msg for msg in decision.failures)
    assert any("desktop-app (macos-latest)" in msg for msg in decision.failures)


def test_cli_plan_and_verify_gate_roundtrip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    cargo_toml = tmp_path / "Cargo.toml"
    _ = cargo_toml.write_text('[package]\nname = "voxtype"\nversion = "2.3.4"\n', encoding="utf-8")
    out_file = tmp_path / "github_output.txt"

    monkeypatch.setenv("EVENT_NAME", "push")
    monkeypatch.setenv("GITHUB_REF_FULL", "refs/heads/dev")
    monkeypatch.setenv("GITHUB_REF_SHORT", "dev")
    monkeypatch.setenv("GITHUB_REPOSITORY_NAME", "talos-hq/talos-vox")
    monkeypatch.setenv("PR_HEAD_REPO", "")
    monkeypatch.setenv("FORGE_POOL_LABELS", "")

    rc = ci_plan.main(["plan", "--cargo-toml", str(cargo_toml), "--github-output", str(out_file)])
    assert rc == 0
    lines = dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines())
    assert lines["use_pool"] == "false"
    assert json.loads(lines["plan"]) == {
        "release_tag": "",
        "run_windows_release": False,
        "try_signing": True,
        "version": "2.3.4",
    }

    jobs_payload = "\n".join(
        json.dumps(
            {
                "name": job.name,
                "conclusion": ci_plan.format_conclusion(job.conclusion),
                "runner_name": job.runner_name,
                "steps": [
                    {
                        "name": step.name,
                        "conclusion": ci_plan.format_conclusion(step.conclusion),
                    }
                    for step in job.steps
                ],
            }
        )
        for job in _all_green_api_jobs()
    )
    jobs_file = tmp_path / "jobs.ndjson"
    _ = jobs_file.write_text(jobs_payload + "\n", encoding="utf-8")
    needs_json = json.dumps(
        {
            job_id: {"result": ci_plan.format_conclusion(conclusion)}
            for job_id, conclusion in _all_green_needs().items()
        }
    )
    monkeypatch.setenv("GITHUB_EVENT_NAME", "schedule")
    rc_gate = ci_plan.main(
        ["verify-gate", "--jobs-json", str(jobs_file), "--needs-json", needs_json]
    )
    assert rc_gate == 0
