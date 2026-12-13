# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

"""Regression tests for the embedded Open Specifications converter in docs/protocols/README.md."""

import ast
import io
from pathlib import Path
import re
import urllib.request
import zipfile

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
README = ROOT / "docs" / "protocols" / "README.md"
WORKFLOW = ROOT / ".github" / "workflows" / "github-frontmatter.yml"

SAMPLE_XML = """<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Line one</w:t><w:br/><w:t>Line two</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Intro</w:t><w:br/><w:t>A | B</w:t></w:r></w:p>
    <w:p><w:r><w:t>P1</w:t><w:br/><w:t>P2</w:t><w:br/><w:t>P3</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Flags</w:t></w:r></w:p>
    <w:tbl><w:tr>
      <w:tc><w:p><w:r><w:t>SYN</w:t></w:r></w:p><w:p><w:r><w:t>0x01</w:t></w:r></w:p></w:tc>
      <w:tc><w:p><w:r><w:t>Start | init</w:t></w:r></w:p><w:p><w:r><w:t>session</w:t></w:r></w:p></w:tc>
    </w:tr></w:tbl>
  </w:body>
</w:document>"""


def extract_converter_snippet(markdown):
    match = re.search(r"```bash\npython - <<'PY'\n(.*?)\nPY\n```", markdown, re.DOTALL)
    assert match, "docs/protocols/README.md: embedded Python converter block not found"
    return match.group(1)


def assert_python_311_compatible(source):
    """Compile source and reject f-string expression backslashes invalid before Python 3.12.

    The Python 3.11 CI matrix job enforces the full 3.11 grammar via `compile()`;
    the AST check supplements Python 3.12+ runs where `feature_version=(3, 11)`
    still accepts PEP 701 backslashes inside f-string expressions.
    """
    compile(source, "docs/protocols/README.md", "exec")
    tree = ast.parse(source, feature_version=(3, 11))
    issues = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.FormattedValue):
            continue
        expr = ast.get_source_segment(source, node.value) or ""
        if "\\" in expr:
            issues.append(f"line {node.lineno}: backslash in f-string expression: {expr}")
    assert not issues, "\n".join(issues)


VALID_PYTHON_311_FSTRINGS = {
    "multiline parenthesized expression in triple-quoted f-string": (
        'x = f"""{(\n    1\n    + 2\n)}"""\n'
    ),
    "nested f-string with distinct quote delimiters": "x = f\"{f'inner {1}'}\"\n",
    "mixed-quote implicitly concatenated f-strings": "x = f'a {1} ' f\"b {d['k']}\"\n",
    "backslash in literal part of f-string": 'x = f"a\\nb {1}"\n',
}


@pytest.mark.parametrize(
    "source",
    VALID_PYTHON_311_FSTRINGS.values(),
    ids=VALID_PYTHON_311_FSTRINGS.keys(),
)
def test_python_311_guard_accepts_valid_fstrings(source):
    assert_python_311_compatible(source)


def test_python_311_guard_rejects_fstring_backslash():
    broken = "x = f\"| {title.replace('|', r'\\|')} |\"\n"
    with pytest.raises((SyntaxError, AssertionError), match="backslash"):
        assert_python_311_compatible(broken)


def test_protocol_readme_snippet_is_python_311_compatible():
    snippet = extract_converter_snippet(README.read_text(encoding="utf-8"))
    assert_python_311_compatible(snippet)


def test_protocol_readme_snippet_executes_end_to_end_offline(tmp_path, monkeypatch):
    snippet = extract_converter_snippet(README.read_text(encoding="utf-8"))
    docx_buf = io.BytesIO()
    with zipfile.ZipFile(docx_buf, "w") as zf:
        zf.writestr("word/document.xml", SAMPLE_XML)
    docx_bytes = docx_buf.getvalue()

    responses = {
        "https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/": (
            b'<a href="https://example.invalid/MS-TDS/%5bMS-TDS%5d-260101.docx">DOCX</a>'
        ),
        "https://learn.microsoft.com/en-us/openspecs/windows_protocols/mc-smp/": (
            b'<a href="https://example.invalid/MC-SMP/%5bMC-SMP%5d-260101.docx">DOCX</a>'
        ),
        "https://example.invalid/MS-TDS/%5bMS-TDS%5d-260101.docx": docx_bytes,
        "https://example.invalid/MC-SMP/%5bMC-SMP%5d-260101.docx": docx_bytes,
    }

    class FakeResponse:
        def __init__(self, payload):
            self._payload = payload

        def read(self):
            return self._payload

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    def fake_urlopen(req, timeout=60):
        url = req.full_url if hasattr(req, "full_url") else req
        assert url in responses, f"unexpected URL: {url}"
        return FakeResponse(responses[url])

    monkeypatch.setattr(urllib.request, "urlopen", fake_urlopen)
    monkeypatch.chdir(tmp_path)
    exec(compile(snippet, "docs/protocols/README.md", "exec"), {})

    local_dir = tmp_path / "docs" / "protocols" / ".local"
    ms_tds = (local_dir / "MS-TDS.md").read_text(encoding="utf-8")
    mc_smp = (local_dir / "MC-SMP.md").read_text(encoding="utf-8")
    index_lines = (local_dir / "section-index.md").read_text(encoding="utf-8").splitlines()

    assert "| SYN 0x01 | Start \\| init session |" in ms_tds
    assert "SYN0x01" not in ms_tds
    assert "| MS-TDS | 1 | Intro A \\| B | 6 |" in index_lines
    assert "| MS-TDS | 1.1 | Flags | 12 |" in index_lines
    assert "| MC-SMP | 1 | Intro A \\| B | 6 |" in index_lines
    assert "| MC-SMP | 1.1 | Flags | 12 |" in index_lines

    docs = {"MS-TDS": ms_tds.splitlines(), "MC-SMP": mc_smp.splitlines()}
    for row in index_lines[4:]:
        parts = [cell.strip() for cell in re.split(r"(?<!\\)\|", row.strip("|"))]
        doc, sec, escaped_title, line_str = parts
        title = escaped_title.replace(r"\|", "|")
        line_no = int(line_str)
        expected_heading = f"{'#' * (sec.count('.') + 1)} {sec} {title}"
        assert docs[doc][line_no - 1] == expected_heading


def test_protocol_readme_triggers_lightweight_workflow():
    config = yaml.load(WORKFLOW.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    paths = config["on"]["pull_request"]["paths"]
    assert "docs/protocols/README.md" in paths
    assert "scripts/test_protocol_docs.py" in paths
    job = config["jobs"]["frontmatter-tests"]
    versions = job["strategy"]["matrix"]["python-version"]
    assert "3.11" in versions and "3.12" in versions
    assert "python -m pytest scripts/test_protocol_docs.py -q" in job["steps"][-1]["run"]
