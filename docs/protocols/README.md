# Wire Protocol References

Protocol documentation used when implementing and verifying `mssql-tds`, `mssql-mock-tds`, and
sibling drivers.

## Official Specifications

- **[[MS-TDS]: Tabular Data Stream Protocol](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/)**
- **[[MC-SMP]: Session Multiplex Protocol](https://learn.microsoft.com/en-us/openspecs/windows_protocols/mc-smp/)**

## Committed Ledger

- [`spec-ambiguities.md`](./spec-ambiguities.md) — section-keyed record of verified places where
  `[MS-TDS]` or `[MC-SMP]` is silent, ambiguous, or disagrees with real SQL Server or
  reference-driver behavior.

## Optional Local Spec Cache (`docs/protocols/.local/`)

Full converted Markdown copies of Microsoft Open Specifications documents are intentionally not
committed to this repository (separate copyright/IPR notice and search noise).

For fast offline lookup by developers and coding agents, place converted copies under the
gitignored `docs/protocols/.local/` directory:

- `docs/protocols/.local/MS-TDS.md`
- `docs/protocols/.local/MC-SMP.md`
- `docs/protocols/.local/section-index.md`

Treat files under `docs/protocols/.local/` as read-only reference copies; when `.local/` is not
present, consult the official Microsoft Learn Open Specifications links above or recreate the cache
below.

### Recreating or updating the local spec cache

Run this whenever `docs/protocols/.local/` is missing and offline lookup is needed, or when a
newer Open Specifications revision is published on Microsoft Learn:

1. Fetch the official `[MS-TDS]` and `[MC-SMP]` Microsoft Learn pages above and extract the first
   `.docx` link under **Published Version** (`[MS-TDS]-YYMMDD.docx` and `[MC-SMP]-YYMMDD.docx`).
2. Convert each downloaded DOCX (`word/document.xml`) to UTF-8 Markdown in
   `docs/protocols/.local/MS-TDS.md` and `docs/protocols/.local/MC-SMP.md`.
   - Microsoft Open Specifications DOCX files store section numbers through OOXML `Heading1`–`Heading6`
     style numbering rather than literal `<w:t>` text (plain `pandoc` drops those numbers), so
     recompute hierarchical section numbers (`1`, `1.1`, `2.2.1`, …) from `Heading1`–`Heading6`
     paragraphs (skipping explicit `w:numId="0"` overrides).
3. Generate `docs/protocols/.local/section-index.md` with `(Doc, Section, Title, Line)` rows from
   the numbered headings so lookups can jump directly by line number.
4. Delete the temporary `.docx` files, spot-check known sections (`MS-TDS 2.2.1.7`,
   `MS-TDS 2.2.3.1.3`, `MC-SMP 2.2.1`), and verify `git status` stays clean (`.local/` is
   gitignored).

Zero-dependency Python 3 command (run from the repository root; requires only standard library
modules and network access to `learn.microsoft.com` and Microsoft's Open Specifications CDN):

```bash
python - <<'PY'
import re, tempfile, urllib.request, zipfile, xml.etree.ElementTree as ET
from pathlib import Path

W = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
NS = {"w": W}
SPECS = [
    ("MS-TDS", "https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/"),
    ("MC-SMP", "https://learn.microsoft.com/en-us/openspecs/windows_protocols/mc-smp/"),
]

def fetch(url):
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.read()

def text_of(elem):
    out = []
    for node in elem.iter():
        tag = node.tag.rsplit("}", 1)[-1]
        if tag == "t" and node.text:
            out.append(node.text)
        elif tag == "tab":
            out.append("\t")
        elif tag == "br":
            out.append("\n")
    return "".join(out)

def convert_docx(docx_path, code, source_url):
    with zipfile.ZipFile(docx_path) as zf:
        body = ET.fromstring(zf.read("word/document.xml")).find("w:body", NS)
    lines, index, counters = [f"<!-- Generated from {source_url}; do not commit -->", ""], [], [0] * 6
    for child in body:
        tag = child.tag.rsplit("}", 1)[-1]
        if tag == "p":
            txt = text_of(child).strip()
            if not txt:
                continue
            ps = child.find("w:pPr/w:pStyle", NS)
            sid = ps.attrib.get(f"{{{W}}}val", "") if ps is not None else ""
            m = re.fullmatch(r"Heading([1-6])", sid)
            if m:
                lvl = int(m.group(1))
                title = re.sub(r"\s+", " ", txt)
                p_num = child.find("w:pPr/w:numPr/w:numId", NS)
                if p_num is not None and p_num.attrib.get(f"{{{W}}}val") == "0":
                    heading = f"{'#' * lvl} {title}"
                else:
                    counters[lvl - 1] += 1
                    for j in range(lvl, 6):
                        counters[j] = 0
                    sec = ".".join(str(counters[j]) for j in range(lvl) if counters[j] > 0)
                    heading = f"{'#' * lvl} {sec} {title}"
                    index.append((code, sec, title, len(lines) + 1))
                lines.extend([heading, ""])
            else:
                lines.extend(txt.splitlines())
                lines.append("")
        elif tag == "tbl":
            rows = [
                [
                    re.sub(r"\s+", " ", " ".join(text_of(p).strip() for p in tc.findall(".//w:p", NS))).strip().replace("|", r"\|")
                    for tc in tr.findall("w:tc", NS)
                ]
                for tr in child.findall("w:tr", NS)
            ]
            rows = [r for r in rows if r]
            if rows:
                cols = max(len(r) for r in rows)
                pad = lambda r: r + [""] * (cols - len(r))
                lines.append("| " + " | ".join(pad(rows[0])) + " |")
                lines.append("| " + " | ".join(["---"] * cols) + " |")
                for r in rows[1:]:
                    lines.append("| " + " | ".join(pad(r)) + " |")
                lines.append("")
    return "\n".join(lines) + "\n", index

out = Path("docs/protocols/.local")
out.mkdir(parents=True, exist_ok=True)
all_index = ["# Protocol Section Index", "", "| Doc | Section | Title | Line |", "| --- | --- | --- | --- |"]
with tempfile.TemporaryDirectory() as tmp:
    for code, page_url in SPECS:
        html = fetch(page_url).decode("utf-8", errors="replace")
        match = re.search(rf'https://[^"\'<>]+/{code}/%5[bB]{code}%5[dD]-[^"\'<>]+\.docx', html)
        if not match:
            raise RuntimeError(f"Published DOCX link not found on {page_url}")
        docx_url = match.group(0)
        docx_path = Path(tmp) / f"{code}.docx"
        docx_path.write_bytes(fetch(docx_url))
        md, entries = convert_docx(docx_path, code, docx_url)
        (out / f"{code}.md").write_text(md, encoding="utf-8")
        for doc, sec, title, line_no in entries:
            escaped_title = title.replace("|", r"\|")
            all_index.append(f"| {doc} | {sec} | {escaped_title} | {line_no} |")
(out / "section-index.md").write_text("\n".join(all_index) + "\n", encoding="utf-8")
print("Wrote", ", ".join(sorted(p.name for p in out.glob("*.md"))))
PY
```

On PowerShell (which does not support `<<'PY'` heredocs), save or pipe the Python body into
`python -` with `@' ... '@ | python -`.
