"""Stdio MCP server for document-workspace tasks (Harvey LAB style). Standard library only.

  python workspace_server.py <workspace dir>      # expects <ws>/documents and <ws>/output

Tools:
  list_documents()                    read   files under documents/ (relative paths, sizes)
  read_document(path, offset, limit)  read   text of a document: .docx/.xlsx/.pptx (zip XML), .pdf (pdftotext), text
  search_documents(query)             read   case-insensitive line search across all documents
  list_output()                       read   files already in output/
  read_output(path)                   read   a file in output/
  write_file(path, content)           write  create or overwrite a file in output/ (the only write)
  append_file(path, content)          write  append to a file in output/ (long deliverables in chunks)
Paths outside the workspace are refused, whatever the agent sends.
"""
import json, os, pathlib, re, shutil, subprocess, sys, zipfile
from xml.etree import ElementTree

WS = DOCS = OUT = None          # set in main(); the module is also imported for doc_text()
MAX_CHARS = 40000


def inside(base, rel):
    p = pathlib.Path(rel)
    p = (p if p.is_absolute() else base / p).resolve()
    if p != base and base not in p.parents:
        raise ValueError(f"path {rel!r} is outside {base.name}/")
    return p


def xml_text(data, para_tags=("p", "row", "si")):
    root = ElementTree.fromstring(data)
    out, line = [], []
    for el in root.iter():
        tag = el.tag.rsplit("}", 1)[-1]
        if tag in ("t", "v") and el.text:
            line.append(el.text)
        elif tag == "tab":
            line.append("\t")
        if tag in para_tags and line:
            out.append("".join(line))
            line = []
    if line:
        out.append("".join(line))
    return "\n".join(out)


def doc_text(p):
    ext = p.suffix.lower()
    if ext in (".docx", ".docm"):
        with zipfile.ZipFile(p) as z:
            parts = [n for n in z.namelist() if re.match(r"word/(document|footnotes|endnotes|header\d*|footer\d*)\.xml$", n)]
            return "\n".join(xml_text(z.read(n)) for n in sorted(parts, key=lambda n: n != "word/document.xml"))
    if ext in (".xlsx", ".xlsm"):
        with zipfile.ZipFile(p) as z:
            shared = []
            if "xl/sharedStrings.xml" in z.namelist():
                root = ElementTree.fromstring(z.read("xl/sharedStrings.xml"))
                shared = ["".join(t.text or "" for t in si.iter() if t.tag.endswith("}t")) for si in root if si.tag.endswith("}si")]
            out = []
            for n in sorted(x for x in z.namelist() if re.match(r"xl/worksheets/sheet\d+\.xml$", x)):
                out.append(f"## {n.rsplit('/', 1)[-1]}")
                root = ElementTree.fromstring(z.read(n))
                for row in root.iter():
                    if not row.tag.endswith("}row"):
                        continue
                    cells = []
                    for c in row:
                        v = next((x.text for x in c if x.tag.endswith("}v")), None)
                        if v is None:
                            v = "".join(t.text or "" for t in c.iter() if t.tag.endswith("}t"))
                        elif c.get("t") == "s" and v.isdigit() and int(v) < len(shared):
                            v = shared[int(v)]
                        cells.append(v or "")
                    out.append("\t".join(cells))
            return "\n".join(out)
    if ext in (".pptx",):
        with zipfile.ZipFile(p) as z:
            slides = sorted((n for n in z.namelist() if re.match(r"ppt/slides/slide\d+\.xml$", n)),
                            key=lambda n: int(re.findall(r"\d+", n)[-1]))
            return "\n\n".join(f"## slide {i + 1}\n" + xml_text(z.read(n)) for i, n in enumerate(slides))
    if ext == ".pdf":
        exe = shutil.which("pdftotext")
        if not exe:
            return "(PDF text extraction needs pdftotext on PATH)"
        return subprocess.run([exe, "-layout", str(p), "-"], capture_output=True, text=True, errors="replace").stdout
    return p.read_text(encoding="utf-8", errors="replace")


TOOLS = [
    {"name": "list_documents", "description": "List the documents in the workspace (relative paths and sizes).",
     "annotations": {"readOnlyHint": True}, "inputSchema": {"type": "object", "properties": {}}},
    {"name": "read_document", "description": "Read the text of a document (docx, xlsx, pptx, pdf, txt, md, csv, eml...). "
     "Long documents are returned in pages: pass offset (characters) to continue.",
     "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"path": {"type": "string", "description": "Path relative to documents/"},
                     "offset": {"type": "integer"}, "limit": {"type": "integer"}}, "required": ["path"]}},
    {"name": "search_documents", "description": "Case-insensitive search for a word or phrase across all documents; returns matching lines.",
     "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}},
    {"name": "list_output", "description": "List files already saved in output/.", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {}}},
    {"name": "read_output", "description": "Read a file you saved in output/.", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}},
    {"name": "write_file", "description": "Create or overwrite a file in output/ (your deliverable). Use the exact file name the task asks for.",
     "annotations": {"readOnlyHint": False, "destructiveHint": False, "idempotentHint": True},
     "inputSchema": {"type": "object", "properties": {"path": {"type": "string", "description": "File name or path relative to output/"},
                     "content": {"type": "string"}}, "required": ["path", "content"]}},
    {"name": "append_file", "description": "Append text to a file in output/ (to write a long deliverable in several parts).",
     "annotations": {"readOnlyHint": False, "destructiveHint": False},
     "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                     "required": ["path", "content"]}},
]


def make_docx(text):
    """A minimal valid .docx from plain text (one paragraph per line), so a judge or a human can open it."""
    import io
    from xml.sax.saxutils import escape
    paras = "".join(f'<w:p><w:r><w:t xml:space="preserve">{escape(l)}</w:t></w:r></w:p>' for l in text.splitlines() or [""])
    files = {
        "[Content_Types].xml": '<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>',
        "_rels/.rels": '<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>',
        "word/document.xml": f'<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{paras}</w:body></w:document>',
    }
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
        for n, c in files.items():
            z.writestr(n, c)
    return buf.getvalue()


def out_path(rel):
    # Accept "memo.md", "output/memo.md" or an absolute path inside output/.
    rel = str(rel).replace("\\", "/")
    if rel.startswith("output/"):
        rel = rel[len("output/"):]
    return inside(OUT, rel)


def call(name, a):
    if name == "list_documents":
        files = [f"{p.relative_to(DOCS).as_posix()} ({p.stat().st_size} bytes)" for p in sorted(DOCS.rglob("*")) if p.is_file()]
        return "\n".join(files) or "(no documents)"
    if name == "read_document":
        text = doc_text(inside(DOCS, a["path"]))
        off, lim = int(a.get("offset") or 0), int(a.get("limit") or MAX_CHARS)
        chunk = text[off:off + min(lim, MAX_CHARS)]
        more = len(text) - (off + len(chunk))
        return chunk + (f"\n\n[... {more} more characters: call again with offset={off + len(chunk)}]" if more > 0 else "")
    if name == "search_documents":
        q, hits = a["query"].lower(), []
        for p in sorted(DOCS.rglob("*")):
            if p.is_file():
                try:
                    lines = doc_text(p).splitlines()
                except Exception:
                    continue
                hits += [f"{p.relative_to(DOCS).as_posix()}:{i + 1}: {l.strip()[:300]}" for i, l in enumerate(lines) if q in l.lower()]
        return "\n".join(hits[:200]) or "(no matches)"
    if name == "list_output":
        return "\n".join(p.relative_to(OUT).as_posix() for p in sorted(OUT.rglob("*")) if p.is_file()) or "(empty)"
    if name == "read_output":
        return out_path(a["path"]).read_text(encoding="utf-8", errors="replace")[:MAX_CHARS]
    if name in ("write_file", "append_file"):
        p = out_path(a["path"])
        p.parent.mkdir(parents=True, exist_ok=True)
        if p.suffix.lower() == ".docx":
            # Keep the text source out of the top level of output/ and rebuild the .docx from it.
            src = OUT / ".soro" / (p.relative_to(OUT).as_posix().replace("/", "__") + ".txt")
            src.parent.mkdir(parents=True, exist_ok=True)
            with open(src, "w" if name == "write_file" else "a", encoding="utf-8") as f:
                f.write(a["content"])
            p.write_bytes(make_docx(src.read_text(encoding="utf-8")))
        else:
            with open(p, "w" if name == "write_file" else "a", encoding="utf-8") as f:
                f.write(a["content"])
        return f"saved output/{p.relative_to(OUT).as_posix()} ({p.stat().st_size} bytes)"
    raise KeyError(name)



def main():
    global WS, DOCS, OUT
    WS = pathlib.Path(sys.argv[1]).resolve()
    DOCS, OUT = WS / "documents", WS / "output"
    OUT.mkdir(parents=True, exist_ok=True)
    for line in sys.stdin:
        m = json.loads(line)
        if "id" not in m:
            continue
        meth, p = m["method"], m.get("params") or {}
        out = {"jsonrpc": "2.0", "id": m["id"]}
        if meth == "initialize":
            out["result"] = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                             "serverInfo": {"name": "lab-workspace", "version": "0.1"}}
        elif meth == "tools/list":
            out["result"] = {"tools": TOOLS}
        elif meth == "tools/call":
            try:
                out["result"] = {"content": [{"type": "text", "text": call(p["name"], p.get("arguments") or {})}]}
            except Exception as e:
                out["result"] = {"content": [{"type": "text", "text": f"error: {e}"}], "isError": True}
        elif meth == "ping":
            out["result"] = {}
        else:
            out["error"] = {"code": -32601, "message": f"method not found: {meth}"}
        sys.stdout.write(json.dumps(out) + "\n")
        sys.stdout.flush()


if __name__ == "__main__":
    main()
