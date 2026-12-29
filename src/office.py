"""Version 1 local Office worker."""
import base64
import contextlib
import io
import json
import sys
from pathlib import Path
from zipfile import ZipFile


MAX_COMPRESSED_BYTES = 32 * 1024 * 1024
MAX_EXPANDED_BYTES = 128 * 1024 * 1024
MAX_ZIP_ENTRIES = 4096


def load_validated_office_buffer(path: Path) -> io.BytesIO:
    size = path.stat().st_size
    if size > MAX_COMPRESSED_BYTES:
        raise ValueError("Compressed Office document exceeds 32 MiB")
    raw = path.read_bytes()
    buf = io.BytesIO(raw)
    with ZipFile(buf) as archive:
        infos = archive.infolist()
        if len(infos) > MAX_ZIP_ENTRIES:
            raise ValueError("Office archive exceeds maximum entry count")
        if sum(item.file_size for item in infos) > MAX_EXPANDED_BYTES:
            raise ValueError("Expanded document exceeds 128 MiB")
        actual_total = 0
        for item in infos:
            with archive.open(item) as stream:
                while True:
                    chunk = stream.read(65536)
                    if not chunk:
                        break
                    actual_total += len(chunk)
                    if actual_total > MAX_EXPANDED_BYTES:
                        raise ValueError("Actual decompressed document exceeds 128 MiB")
    buf.seek(0)
    return buf


def convert(req):
    path = Path(req["path"])
    if req["version"] != 1 or req["operation"] not in ("read", "write") or path.suffix.lower() not in (".docx", ".pptx"):
        raise ValueError("Unsupported Office request")
    writing = req["operation"] == "write"
    source = None if writing else load_validated_office_buffer(path)
    lines = req["content"].splitlines() if writing else []
    if path.suffix.lower() == ".docx":
        from docx import Document
        from docx.table import Table
        document = Document(source)
        if writing:
            for line in lines:
                if line.startswith("# "):
                    document.add_heading(line[2:], level=1)
                else:
                    document.add_paragraph(line)
        else:
            for block in document.iter_inner_content():
                if isinstance(block, Table):
                    for row in block.rows:
                        print("\t".join(cell.text for cell in row.cells))
                else:
                    print(block.text)
    else:
        from pptx import Presentation
        document = Presentation(source)
        if writing:
            slide = None
            for line in lines or [""]:
                if slide is None or line.startswith("# "):
                    slide = document.slides.add_slide(document.slide_layouts[1])
                    slide.shapes.title.text = line.removeprefix("# ")
                    body = slide.placeholders[1].text_frame
                    continue
                paragraph = body.add_paragraph() if body.text else body.paragraphs[0]
                paragraph.text = line
        else:
            for index, slide in enumerate(document.slides, start=1):
                print(f"[Slide {index}]")
                for shape in slide.shapes:
                    if shape.has_text_frame:
                        print(shape.text)
                    elif shape.has_table:
                        for row in shape.table.rows:
                            print("\t".join(cell.text for cell in row.cells))
    if writing:
        output = io.BytesIO()
        document.save(output)
        return base64.b64encode(output.getvalue()).decode("ascii")


def main():
    try:
        req = json.load(sys.stdin)
        text = io.StringIO()
        with contextlib.redirect_stdout(text):
            binary = convert(req)
        response = {"version": 1, "result": binary if binary is not None else text.getvalue()}
        code = 0
    except ImportError as exc:
        response = {"version": 1, "error": {"kind": "dependency", "message": f"{exc}. Install in this interpreter: python -m pip install python-docx>=1.1.2 python-pptx"}}
        code = 2
    except Exception as exc:
        response = {"version": 1, "error": {"kind": "conversion", "message": str(exc)}}
        code = 1
    print(json.dumps(response))
    return code


if __name__ == "__main__":
    sys.exit(main())
