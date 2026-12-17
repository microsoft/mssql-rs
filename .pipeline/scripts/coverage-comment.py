# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Render the PR coverage comment from a merged Cobertura report and post it.

The comment is sticky: a hidden marker identifies it, and later builds of the
same PR edit it in place. Posting authenticates as a GitHub App whose
installation token is limited to one repository and to pull_requests: write.
`render` runs diff-cover and gets no secrets; `post` holds the app key and uses
only the standard library and the openssl CLI.
"""

import argparse
import base64
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path

MARKER = "<!-- ado-coverage-report -->"
BUILD_LINE = re.compile(r"<!-- ado-coverage-build: (\d+) sha: [0-9a-f]* -->")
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


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def load_private_key(value: str) -> bytes:
    # ADO secret fields are single-line, so the PEM may arrive as pasted (with its
    # line breaks turned into spaces), with literal \n escapes, or base64-encoded.
    value = value.replace("\\n", "\n").strip()
    if "-----BEGIN" not in value:
        value = base64.b64decode(value, validate=True).decode("ascii")
    pem = re.fullmatch(r"\s*-----BEGIN ([A-Z ]+)-----(.+?)-----END \1-----\s*", value, re.DOTALL)
    if not pem:
        raise ValueError("GITHUB_APP_PRIVATE_KEY is not a PEM private key")
    label, body = pem.group(1), re.sub(r"\s", "", pem.group(2))
    lines = [body[i:i + 64] for i in range(0, len(body), 64)]
    return "\n".join([f"-----BEGIN {label}-----", *lines, f"-----END {label}-----", ""]).encode()

def app_jwt(app_id: str, key_pem: bytes) -> str:
    now = int(time.time())
    header = b64url(json.dumps({"alg": "RS256", "typ": "JWT"}).encode())
    # Backdated to tolerate clock skew; GitHub caps the lifetime at 10 minutes.
    payload = b64url(json.dumps({"iat": now - 60, "exp": now + 540, "iss": app_id}).encode())
    signing_input = f"{header}.{payload}".encode("ascii")
    with tempfile.TemporaryDirectory() as directory:
        key_path = Path(directory) / "app.pem"
        fd = os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "wb") as key_file:
            key_file.write(key_pem)
        signature = subprocess.run(
            ["openssl", "dgst", "-sha256", "-sign", str(key_path)],
            input=signing_input,
            capture_output=True,
            check=True,
            timeout=TIMEOUT_SECONDS,
        ).stdout
    return f"{header}.{payload}.{b64url(signature)}"


def github(method: str, url: str, token: str, scheme: str, body: object = None):
    request = urllib.request.Request(
        url if url.startswith("https://") else API + url,
        method=method,
        data=None if body is None else json.dumps(body).encode("utf-8"),
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"{scheme} {token}",
            "User-Agent": "mssql-rs-ado-coverage-comment",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as response:
            return json.loads(response.read() or b"null"), response.headers.get("Link", "")
    except urllib.error.HTTPError as error:
        # The response body is safe to show; request headers carry the token.
        detail = error.read(500).decode("utf-8", "replace")
        raise RuntimeError(f"{method} {request.full_url} failed: {error.code} {detail}") from None


def next_link(link: str) -> str | None:
    for part in link.split(","):
        url, _, rel = part.partition(";")
        if 'rel="next"' in rel:
            return url.strip().strip("<>")
    return None


def post_comment(
    repo: str, pr: str, body: str, build_id: int, head_sha: str, app_id: str, key_pem: bytes
) -> None:
    jwt = app_jwt(app_id, key_pem)
    app, _ = github("GET", "/app", jwt, "Bearer")
    bot_login = f"{app['slug']}[bot]"
    installation, _ = github("GET", f"/repos/{repo}/installation", jwt, "Bearer")
    grant, _ = github(
        "POST",
        f"/app/installations/{installation['id']}/access_tokens",
        jwt,
        "Bearer",
        {"repositories": [repo.split("/", 1)[1]], "permissions": {"pull_requests": "write"}},
    )
    token = grant["token"]

    matches = []
    url: str | None = f"/repos/{repo}/issues/{pr}/comments?per_page=100"
    while url:
        page, link = github("GET", url, token, "token")
        matches += [
            c for c in page
            if c["user"]["login"] == bot_login and MARKER in (c.get("body") or "")
        ]
        url = next_link(link)

    # A build of a superseded revision must not publish, even when no newer
    # build has written yet. Checked right before writing so a build that
    # finishes after a push (or a retry of an old build) stays quiet.
    pull, _ = github("GET", f"/repos/{repo}/pulls/{pr}", token, "token")
    current = pull["head"]["sha"]
    if current.lower() != head_sha.lower():
        print(f"Skipping: this build covers {head_sha}, but the PR head is now {current}")
        return

    if not matches:
        created, _ = github(
            "POST", f"/repos/{repo}/issues/{pr}/comments", token, "token", {"body": body}
        )
        print(f"Posted coverage comment {created['html_url']}")
        return

    # Builds of one PR can finish out of order; never replace a newer report.
    recorded = [int(m.group(1)) for c in matches if (m := BUILD_LINE.search(c.get("body") or ""))]
    if recorded and max(recorded) > build_id:
        print(f"Skipping: a newer build ({max(recorded)}) already wrote the coverage comment")
        return
    matches.sort(key=lambda c: (c["created_at"], c["id"]))
    keep, duplicates = matches[0], matches[1:]
    github("PATCH", f"/repos/{repo}/issues/comments/{keep['id']}", token, "token", {"body": body})
    print(f"Updated coverage comment {keep['html_url']}")
    for duplicate in duplicates:
        github("DELETE", f"/repos/{repo}/issues/comments/{duplicate['id']}", token, "token")
        print(f"Deleted duplicate coverage comment {duplicate['html_url']}")

def unset(value: str | None) -> bool:
    # ADO leaves an undefined variable as its literal macro text.
    return not value or value.startswith("$(")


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
    app_id = os.environ.get("GITHUB_APP_ID")
    key = os.environ.get("GITHUB_APP_PRIVATE_KEY")
    if unset(app_id) or unset(key):
        warn("GitHub App credentials are not available to this build; skipping the coverage comment")
        return 0
    try:
        body = args.body.read_text(encoding="utf-8")
        post_comment(
            args.repo, args.pr, body, args.build_id, args.head_sha, app_id, load_private_key(key)
        )
    except Exception as error:  # noqa: BLE001 - the comment must never fail validation
        warn(f"Coverage comment not posted: {error}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    # Rendering runs diff-cover over the PR checkout, so it gets no secrets.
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
    post_parser.add_argument("--repo", required=True)
    post_parser.add_argument("--pr", required=True)
    post_parser.add_argument("--build-id", type=int, required=True)
    post_parser.add_argument("--head-sha", required=True)
    post_parser.set_defaults(handler=post_command)
    args = parser.parse_args()
    return args.handler(args)

if __name__ == "__main__":
    sys.exit(main())
