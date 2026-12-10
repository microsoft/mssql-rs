# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Classify SQL-host consumers from the current Azure Pipelines timeline."""

from datetime import datetime
import json
import os
import re
import sys

SUCCESS_RESULTS = {"succeeded", "succeededWithIssues"}
FAILED_RESULTS = {"failed", "canceled", "abandoned"}
NAME = re.compile(r"[A-Za-z0-9_.-]+\Z")


def timestamp(value):
    if not value:
        return None
    return datetime.fromisoformat(value.replace("Z", "+00:00"))


def classify(data, consumers, stage_name, stage_attempt, sentinel_suffix):
    if not isinstance(data, dict):
        raise ValueError("Timeline and artifacts must be JSON objects")
    timeline = data.get("timeline")
    artifacts_response = data.get("artifacts")
    if not isinstance(timeline, dict) or not isinstance(artifacts_response, dict):
        raise ValueError("Timeline and artifacts must be JSON objects")
    records = timeline.get("records")
    artifacts = artifacts_response.get("value")
    if not isinstance(records, list) or not isinstance(artifacts, list):
        raise ValueError("Timeline records or artifact list is missing")

    artifact_names = {
        item.get("name") for item in artifacts
        if isinstance(item, dict) and isinstance(item.get("name"), str)
    }
    stage_start = None
    latest = {}
    for record in records:
        if not isinstance(record, dict):
            continue
        if record.get("type") == "Stage":
            if record.get("identifier") == stage_name and record.get("attempt") == stage_attempt:
                stage_start = timestamp(record.get("startTime"))
            continue
        if record.get("type") != "Job":
            continue
        identifier = record.get("identifier")
        attempt = record.get("attempt")
        if not isinstance(identifier, str) or type(attempt) is not int or attempt < 1:
            continue
        if identifier not in latest or attempt > latest[identifier]["attempt"]:
            latest[identifier] = record

    waiting = []
    active = []
    failed = []
    for consumer in consumers:
        identifier = f"{stage_name}.{consumer['job']}"
        sentinel = f"{consumer['sentinel']}{sentinel_suffix}"
        record = latest.get(identifier)
        if stage_start is None or record is None or record.get("state") != "completed":
            waiting.append(identifier)
            active.append(sentinel)
            continue

        result = record.get("result")
        if result == "skipped":
            continue

        # The timeline retains completed jobs that weren't selected for retry.
        # A job's attempt counter only orders retries of that same job.
        finish = timestamp(record.get("finishTime"))
        if finish is None or finish < stage_start:
            if finish is not None and result in SUCCESS_RESULTS:
                continue
            waiting.append(identifier)
            active.append(sentinel)
        elif result in SUCCESS_RESULTS:
            if sentinel not in artifact_names:
                waiting.append(f"{identifier} (missing {sentinel})")
                active.append(sentinel)
        elif result in FAILED_RESULTS:
            failed.append(f"{identifier} ({result})")
        else:
            failed.append(f"{identifier} (unexpected result {result!r})")

    return {
        "active": active,
        "waiting": waiting,
        "failed": failed,
        "complete": not waiting,
    }


def main():
    stage_name = os.environ.get("SYSTEM_STAGENAME", "")
    if not NAME.fullmatch(stage_name):
        raise ValueError("SYSTEM_STAGENAME is missing or invalid")
    try:
        stage_attempt = int(os.environ.get("SYSTEM_STAGEATTEMPT", ""))
    except ValueError as exc:
        raise ValueError("SYSTEM_STAGEATTEMPT is missing or invalid") from exc
    if stage_attempt < 1:
        raise ValueError("SYSTEM_STAGEATTEMPT must be positive")

    consumers = json.loads(os.environ.get("EXPECTED_CONSUMERS", ""))
    if not isinstance(consumers, list) or not consumers:
        raise ValueError("EXPECTED_CONSUMERS must be a non-empty JSON array")
    seen = set()
    for consumer in consumers:
        if not isinstance(consumer, dict) or set(consumer) != {"job", "sentinel"}:
            raise ValueError("Each expected consumer must contain job and sentinel")
        if any(not isinstance(consumer[key], str) or not NAME.fullmatch(consumer[key])
               for key in ("job", "sentinel")):
            raise ValueError("Consumer job and sentinel names must be valid")
        if consumer["sentinel"] in seen:
            raise ValueError(f"Duplicate consumer sentinel {consumer['sentinel']!r}")
        seen.add(consumer["sentinel"])

    sentinel_suffix = os.environ.get("SENTINEL_SUFFIX", "")
    if sentinel_suffix and not re.fullmatch(r"-[A-Za-z0-9_.-]+", sentinel_suffix):
        raise ValueError("SENTINEL_SUFFIX is invalid")
    report = classify(json.load(sys.stdin), consumers, stage_name, stage_attempt, sentinel_suffix)
    for sentinel in report["active"]:
        print(f"active\t{sentinel}")
    for identifier in report["waiting"]:
        print(f"waiting\t{identifier}")
    for identifier in report["failed"]:
        print(f"failed\t{identifier}")
    print(f"complete\t{str(report['complete']).lower()}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        sys.exit(2)
