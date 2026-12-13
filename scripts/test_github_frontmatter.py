# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""The YAML frontmatter of the Copilot customization files under .github.

Copilot leaves out a skill, instruction or agent file whose frontmatter does not
parse, without an error, so these tests parse every one.
"""

from pathlib import Path
import re

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
GITHUB = ROOT / ".github"
WORKFLOW = GITHUB / "workflows" / "github-frontmatter.yml"

SKILLS = sorted(GITHUB.glob("skills/*/SKILL.md"))
INSTRUCTIONS = sorted(GITHUB.glob("instructions/*.instructions.md"))
AGENTS = sorted(GITHUB.glob("agents/*.agent.md"))
# Files their loaders read through a frontmatter block, so they must have one.
REQUIRED = [*SKILLS, *INSTRUCTIONS, *AGENTS]
# Every file with a frontmatter block, prompts included.
WITH_FRONTMATTER = sorted(
    {*REQUIRED, *(path for path in GITHUB.rglob("*.md") if path.read_bytes().startswith(b"---"))}
)


def _name(path):
    return path.relative_to(ROOT).as_posix() if path.is_relative_to(ROOT) else path.name


def frontmatter(path):
    """The parsed frontmatter block of `path`, or `None` if it has none."""
    text = path.read_text(encoding="utf-8").replace("\r\n", "\n")
    if not text.startswith("---\n"):
        return None
    end = text.find("\n---\n", 3)
    if end == -1:
        pytest.fail(f"{_name(path)}: no closing --- after the frontmatter")
    try:
        return yaml.safe_load(text[4:end])
    except yaml.YAMLError as error:
        pytest.fail(f"{_name(path)}: frontmatter is not valid YAML: {error}")


def test_customization_files_are_found():
    assert SKILLS and INSTRUCTIONS


# The gate's failure path: a multi-line plain description whose second line
# holds a colon does not parse as YAML, and neither does a block left open.
BROKEN = {
    "colon in a plain scalar": "---\nname: x\ndescription: one\n  protocol: two\n---\n",
    "no closing marker": "---\nname: x\ndescription: one\n",
}


@pytest.mark.parametrize("text", BROKEN.values(), ids=BROKEN.keys())
def test_a_broken_frontmatter_fails_the_check(tmp_path, text):
    path = tmp_path / "SKILL.md"
    path.write_text(text, encoding="utf-8")
    with pytest.raises(pytest.fail.Exception):
        frontmatter(path)


def test_a_folded_description_with_a_colon_parses(tmp_path):
    path = tmp_path / "SKILL.md"
    path.write_text("---\nname: x\ndescription: >-\n  one\n  protocol: two\n---\n", encoding="utf-8")
    assert frontmatter(path) == {"name": "x", "description": "one protocol: two"}


@pytest.mark.parametrize("path", WITH_FRONTMATTER, ids=_name)
def test_frontmatter_is_a_mapping_of_named_strings(path):
    data = frontmatter(path)
    if data is None and path not in REQUIRED:
        pytest.fail(f"{_name(path)}: starts with --- but has no frontmatter block")
    assert isinstance(data, dict), f"{_name(path)}: frontmatter is {type(data).__name__}, not a mapping"
    for key in ("name", "description", "applyTo", "mode"):
        if key in data:
            value = data[key]
            assert isinstance(value, str) and value.strip(), f"{_name(path)}: {key} is {value!r}"


@pytest.mark.parametrize("path", SKILLS, ids=_name)
def test_a_skill_is_named_for_its_directory_and_described(path):
    data = frontmatter(path)
    assert isinstance(data, dict), f"{_name(path)}: no frontmatter mapping"
    assert data.get("name") == path.parent.name
    assert isinstance(data.get("description"), str) and data["description"].strip()


@pytest.mark.parametrize("path", INSTRUCTIONS, ids=_name)
def test_instructions_name_the_paths_they_apply_to(path):
    data = frontmatter(path)
    assert isinstance(data, dict), f"{_name(path)}: no frontmatter mapping"
    assert isinstance(data.get("applyTo"), str) and data["applyTo"].strip()


def _matches_actions_glob(path, pattern):
    """Match a POSIX path against a GitHub Actions `paths` glob pattern."""
    parts = []
    index = 0
    while index < len(pattern):
        if pattern[index : index + 3] == "**/":
            parts.append("(?:[^/]+/)*")
            index += 3
        elif pattern[index : index + 2] == "**":
            parts.append(".*")
            index += 2
        elif pattern[index] == "*":
            parts.append("[^/]*")
            index += 1
        elif pattern[index] == "?":
            parts.append("[^/]")
            index += 1
        else:
            parts.append(re.escape(pattern[index]))
            index += 1
    return re.fullmatch("".join(parts), path) is not None


@pytest.mark.parametrize(
    "path",
    [
        ".github/copilot-instructions.md",
        ".github/instructions/example.instructions.md",
        ".github/skills/example/SKILL.md",
        ".github/agents/example.agent.md",
        ".github/prompts/example.prompt.md",
        ".github/workflows/github-frontmatter.yml",
        "scripts/test_github_frontmatter.py",
        *(_name(path) for path in WITH_FRONTMATTER),
    ],
)
def test_customization_only_changes_trigger_frontmatter_workflow(path):
    config = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    pr_trigger = config["on"]["pull_request"]
    assert "paths-ignore" not in pr_trigger
    patterns = pr_trigger["paths"]
    assert any(_matches_actions_glob(path, pattern) for pattern in patterns), (path, patterns)
    assert not any(_matches_actions_glob("mssql-tds/src/lib.rs", pattern) for pattern in patterns)
    assert config["permissions"] == {}
    job = config["jobs"]["frontmatter-tests"]
    assert job["permissions"] == {"contents": "read"}
    assert job["steps"][0]["with"]["persist-credentials"] == "false"
    assert "python -m pytest scripts/test_github_frontmatter.py -q" in job["steps"][-1]["run"]
