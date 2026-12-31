#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
"""Checks capability skips recorded by the Rust, Python and ODBC test helpers.

Each skip log line is "<capability> <suite>::<test>". With --allow-list, every
skip must be listed there (lines are the same format, '#' starts a comment).
Without DB_CAPABILITIES set (a full SQL Server job), any skip is an error.
Counts per capability are printed and written to --summary when given.
"""
import argparse
import collections
import sys

KNOWN_CAPABILITIES = {
    "use_database",
    "cross_database_reference",
    "alter_database",
    "create_schema",
    "login_system_db",
    "system_dbs_listed",
    "alias_type_names",
    "utf8_binary_fetch",
}


def read_entries(path):
    entries = []
    with open(path, encoding="utf-8") as f:
        for raw in f:
            line = raw.split("#", 1)[0].strip()
            if line:
                entries.append(" ".join(line.split()))
    return entries


def check(skips, allowed, expect_none):
    errors = []
    for entry in sorted(set(skips)):
        capability = entry.split(" ", 1)[0]
        if capability not in KNOWN_CAPABILITIES:
            errors.append(f"unknown capability in skip: {entry}")
        elif expect_none:
            errors.append(f"capability skip on a full SQL Server job: {entry}")
        elif entry not in allowed:
            errors.append(f"skip not in allow-list: {entry}")
    return errors


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--allow-list")
    parser.add_argument("--summary")
    parser.add_argument("--expect-none", action="store_true")
    parser.add_argument("logs", nargs="*")
    args = parser.parse_args(argv)

    skips = []
    for path in args.logs:
        try:
            skips.extend(read_entries(path))
        except FileNotFoundError:
            pass

    allowed = set(read_entries(args.allow_list)) if args.allow_list else set()
    errors = check(skips, allowed, args.expect_none)

    unique = sorted(set(skips))
    counts = collections.Counter(entry.split(" ", 1)[0] for entry in unique)
    lines = [f"capability skips: {len(unique)} tests"]
    lines += [f"  {cap}: {n}" for cap, n in sorted(counts.items())]
    lines += [f"ERROR {e}" for e in errors]
    report = "\n".join(lines)
    print(report)
    if args.summary:
        with open(args.summary, "w", encoding="utf-8") as f:
            f.write(report + "\n")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
