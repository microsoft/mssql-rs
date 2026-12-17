# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Render the PR coverage comment from a merged Cobertura report and post it.

The comment is sticky: a hidden marker identifies it, and later builds of the
same PR edit it in place. `render` runs diff-cover; `post` uses the Azure
Pipelines checkout token and only the standard library.
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path

MARKER = "<!-- ado-coverage-report -->"
BUILD_LINE = re.compile(r"<!-- ado-coverage-build: (\d+) sha: [0-9a-f]+ -->")
BOT_LOGIN = "azure-pipelines[bot]"
DIFF_TARGET = 85
LOWEST_FILES = 10
# GitHub rejects comment bodies over 65536 characters.
SUMMARY_LIMIT = 50000
API = "https://api.github.com"
TIMEOUT_SECONDS = 30


def safe(text: object) -> str:
    # The agent runs any output line containing ##vso[ as a logging command
    # (task.prependpath would put PR files ahead of python and openssl in the
    # post step), and the Cobertura file and diff come from the PR.
    return str(text).replace("##", "# #")


def warn(message: object) -> None:
    # A newline would start an unescaped line, so keep the warning on one.
    print(f"##vso[task.logissue type=warning]{' '.join(safe(message).split())}")


def file_coverage(root: ET.Element) -> list[tuple[str, int, int]]:
    files: dict[str, dict[int, bool]] = {}
    for cls in root.iter("class"):
        lines = files.setdefault(cls.get("filename", ""), {})
        for line in cls.iter("line"):
            number = int(line.get("number", "0"))
            lines[number] = lines.get(number, False) or int(line.get("hits", "0")) > 0
    return [
        (name, sum(lines.values()), len(lines))
        for name, lines in files.items()
        if name and lines
    ]


def overall_coverage(root: ET.Element, files: list[tuple[str, int, int]]) -> tuple[int, int]:
    covered, valid = root.get("lines-covered"), root.get("lines-valid")
    if covered is not None and valid is not None:
        return int(covered), int(valid)
    return sum(f[1] for f in files), sum(f[2] for f in files)


def percent(covered: int, total: int) -> str:
    return "N/A" if total == 0 else f"{covered * 100 / total:.1f}%"


def lowest_files(files: list[tuple[str, int, int]]) -> str:
    ranked = sorted(files, key=lambda f: (f[1] / f[2], f[0]))[:LOWEST_FILES]
    if not ranked:
        return "No detailed file data available"
    return "\n".join(f"{name.replace('`', '')}: {percent(c, t)}" for name, c, t in ranked)


def run_diff_cover(coverage: Path, repo_root: Path, compare: str, work: Path) -> tuple[str, str]:
    report_json = work / "diff-coverage.json"
    report_md = work / "diff-coverage.md"
    result = subprocess.run(
        [
            sys.executable, "-I", "-m", "diff_cover.diff_cover_tool", str(coverage),
            f"--compare-branch={compare}",
            # HEAD is the PR merge commit, so its first parent is the target
            # branch tip. Two-dot diffing needs no merge base, which a shallow
            # checkout may not contain.
            "--diff-range-notation=..",
            "--ignore-staged", "--ignore-unstaged",
            "--format", f"json:{report_json},markdown:{report_md}",
        ],
        cwd=repo_root,
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=300,
    )
    print(safe(result.stdout))
    if result.returncode != 0:
        raise RuntimeError(f"diff-cover exited {result.returncode}: {result.stderr.strip()[:500]}")
    data = json.loads(report_json.read_text(encoding="utf-8"))
    diff_pct = "N/A" if not data.get("total_num_lines") else f"{data['total_percent_covered']:g}%"
    summary = report_md.read_text(encoding="utf-8")
    if len(summary) > SUMMARY_LIMIT:
        summary = summary[:SUMMARY_LIMIT] + "\n\n_Report truncated to fit a PR comment._"
    return diff_pct, summary


def marker(build_id: int, head_sha: str) -> str:
    return f"{MARKER}\n<!-- ado-coverage-build: {build_id} sha: {head_sha} -->"


def render(
    marker_lines: str, diff_pct: str, summary: str, covered: int, total: int, lowest: str,
    build_url: str,
) -> str:
    return f"""{marker_lines}
# 📊 Code Coverage Report

<table>
<tr>
<td align="center" width="200">

### 🔥 Diff Coverage
### **{diff_pct}**
<br>
</td>
<td align="center" width="200">

### 🎯 Overall Coverage
### **{percent(covered, total)}**
<br>
</td>
<td>

**📈 Total Lines Covered:** `{covered}` out of `{total}`  
**📁 Project:** `mssql-tds + mssql-odbc + mssql-py-core`  
**ℹ️ Note:** the diff coverage target is {DIFF_TARGET}%; it is reported, not enforced.

</td>
</tr>
</table>

---

{summary.strip()}

---
### 📋 Files Needing Attention

<details>
<summary>📉 <strong>Files with overall lowest coverage</strong> (click to expand)</summary>
<br>

```diff
{lowest}
```

</details>

---
### 🔗 Quick Links

<table>
<tr>
<td align="left" width="200">
<b>⚙️ Build Summary</b>
</td>
<td align="left">
<b>📋 Coverage Details</b>
</td>
</tr>
<tr>
<td align="left" width="200">

[View Azure DevOps Build]({build_url})

</td>
<td align="left">

[Browse Full Coverage Report]({build_url}&view=codecoverage-tab)

</td>
</tr>
</table>
"""


def github(method: str, url: str, token: str, body: object = None):
    if url.startswith("/"):
        url = API + url
    elif not url.startswith(API + "/"):
        raise ValueError("Unexpected GitHub pagination URL")
    request = urllib.request.Request(
        url,
        method=method,
        data=None if body is None else json.dumps(body).encode("utf-8"),
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": "mssql-rs-ado-coverage-comment",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    request.add_unredirected_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as response:
            return json.loads(response.read() or b"null"), response.headers.get("Link", "")
    except urllib.error.HTTPError as error:
        raise RuntimeError(f"GitHub {method} returned HTTP {error.code}") from None


def next_link(link: str) -> str | None:
    for part in link.split(","):
        url, _, rel = part.partition(";")
        if 'rel="next"' in rel:
            return url.strip().strip("<>")
    return None


def post_comment(repo: str, pr: str, body: str, build_id: int, head_sha: str, token: str) -> None:
    matches = []
    recorded = []
    url: str | None = f"/repos/{repo}/issues/{pr}/comments?per_page=100"
    while url:
        page, link = github("GET", url, token)
        for comment in page:
            if comment["user"]["login"] != BOT_LOGIN:
                continue
            lines = (comment.get("body") or "").split("\n", 2)
            if len(lines) >= 2 and lines[0] == MARKER and (match := BUILD_LINE.fullmatch(lines[1])):
                matches.append(comment)
                recorded.append(int(match.group(1)))
        url = next_link(link)

    # A build of a superseded revision must not publish, even when no newer
    # build has written yet. Checked right before writing so a build that
    # finishes after a push (or a retry of an old build) stays quiet.
    pull, _ = github("GET", f"/repos/{repo}/pulls/{pr}", token)
    current = pull["head"]["sha"]
    if current.lower() != head_sha.lower():
        print(f"Skipping: this build covers {head_sha}, but the PR head is now {current}")
        return

    if not matches:
        created, _ = github(
            "POST", f"/repos/{repo}/issues/{pr}/comments", token, {"body": body}
        )
        print(f"Posted coverage comment {created['html_url']}")
        return

    # Builds of one PR can finish out of order.
    if recorded and max(recorded) > build_id:
        print(f"Skipping: a newer build ({max(recorded)}) already wrote the coverage comment")
        return
    matches.sort(key=lambda c: (c["created_at"], c["id"]))
    keep, duplicates = matches[0], matches[1:]
    github("PATCH", f"/repos/{repo}/issues/comments/{keep['id']}", token, {"body": body})
    print(f"Updated coverage comment {keep['html_url']}")
    for duplicate in duplicates:
        github("DELETE", f"/repos/{repo}/issues/comments/{duplicate['id']}", token)
        print(f"Deleted duplicate coverage comment {duplicate['html_url']}")

def render_command(args: argparse.Namespace) -> int:
    # A traceback would echo PR-controlled values such as a bad line number.
    try:
        return render_body(args)
    except Exception as error:  # noqa: BLE001
        warn(f"Coverage comment not rendered: {type(error).__name__}: {error}")
        return 1


def render_body(args: argparse.Namespace) -> int:
    root = ET.parse(args.coverage).getroot()
    if root.tag != "coverage":
        raise ValueError("Expected a Cobertura coverage root")
    files = file_coverage(root)
    covered, total = overall_coverage(root, files)
    with tempfile.TemporaryDirectory() as work:
        diff_pct, summary = run_diff_cover(
            args.coverage.resolve(), args.repo_root, args.compare_branch, Path(work)
        )
    body = render(
        marker(args.build_id, args.head_sha), diff_pct, summary, covered, total,
        lowest_files(files), args.build_url,
    )
    args.body_out.write_text(body, encoding="utf-8", newline="\n")
    print(safe(f"Diff coverage {diff_pct}, overall {percent(covered, total)} ({covered}/{total})"))
    return 0


def post_command(args: argparse.Namespace) -> int:
    try:
        try:
            token = args.token_file.read_text(encoding="ascii").strip()
        except FileNotFoundError:
            token = ""
        finally:
            args.token_file.unlink(missing_ok=True)
        if not token:
            warn("Azure Pipelines checkout token is not available; skipping the coverage comment")
            return 0
        body = args.body.read_text(encoding="utf-8")
        post_comment(args.repo, args.pr, body, args.build_id, args.head_sha, token)
    except Exception as error:  # noqa: BLE001 - the comment must never fail validation
        warn(f"Coverage comment not posted: {error}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    render_parser = commands.add_parser("render", help="write the comment body")
    render_parser.add_argument("--coverage", type=Path, required=True)
    render_parser.add_argument("--repo-root", type=Path, default=Path("."))
    render_parser.add_argument("--compare-branch", default="HEAD^1")
    render_parser.add_argument("--build-url", required=True)
    render_parser.add_argument("--build-id", type=int, required=True)
    render_parser.add_argument("--head-sha", required=True)
    render_parser.add_argument("--body-out", type=Path, required=True)
    render_parser.set_defaults(handler=render_command)
    post_parser = commands.add_parser("post", help="post or update the sticky comment")
    post_parser.add_argument("--body", type=Path, required=True)
    post_parser.add_argument("--token-file", type=Path, required=True)
    post_parser.add_argument("--repo", required=True)
    post_parser.add_argument("--pr", required=True)
    post_parser.add_argument("--build-id", type=int, required=True)
    post_parser.add_argument("--head-sha", required=True)
    post_parser.set_defaults(handler=post_command)
    args = parser.parse_args()
    return args.handler(args)

if __name__ == "__main__":
    sys.exit(main())
