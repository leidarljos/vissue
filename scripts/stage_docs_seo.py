#!/usr/bin/env python3
"""Stage robots.txt, llms.txt, llms-full.txt, _headers, agent-skills, and sitemap.xml."""
from __future__ import annotations

import hashlib
import json
import pathlib
import re
import sys
import xml.etree.ElementTree as ET


def full_text(src: pathlib.Path, index: str, base: str) -> str:
    """The summary of `llms.txt` and every page it links, as one text."""
    parts = [index.partition("\n## ")[0].strip()]
    for page in re.findall(rf"\({re.escape(base)}([\w./-]+)\.html\)", index):
        body = (src / f"{page}.rst").read_text(encoding="utf-8").strip()
        parts.append(f"{base}{page}.html\n\n{body}")
    return "\n\n".join(parts) + "\n"


def headers_text() -> str:
    link = ", ".join(
        [
            '</llms.txt>; rel="alternate"; type="text/markdown"',
            '</llms-full.txt>; rel="alternate"; type="text/markdown"',
            '</.well-known/agent-skills/index.json>; rel="service-doc"; type="application/json"',
            '</sitemap.xml>; rel="sitemap"; type="application/xml"',
        ]
    )
    return (
        "/*\n"
        "  Vary: Accept\n"
        f"  Link: {link}\n\n"
        "/llms.txt\n"
        "  Content-Type: text/markdown; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/llms-full.txt\n"
        "  Content-Type: text/markdown; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/.well-known/agent-skills/index.json\n"
        "  Content-Type: application/json; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  Cache-Control: public, max-age=3600\n"
    )


def agent_skills_payload(base: str, guide_bytes: bytes, full_bytes: bytes) -> dict[str, object]:
    base_url = base.rstrip("/")
    return {
        "$schema": "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
        "skills": [
            {
                "name": "vissue-guide",
                "type": "guide",
                "description": (
                    "Concise CLI reference, org-mode issue tracker model, and workflows "
                    "for vissue."
                ),
                "url": f"{base_url}/llms.txt",
                "digest": f"sha256:{hashlib.sha256(guide_bytes).hexdigest()}",
            },
            {
                "name": "vissue-full-reference",
                "type": "guide",
                "description": "Complete concatenated vissue documentation manual in Markdown.",
                "url": f"{base_url}/llms-full.txt",
                "digest": f"sha256:{hashlib.sha256(full_bytes).hexdigest()}",
            },
        ],
    }


def main() -> int:
    if len(sys.argv) != 4:
        print(f"usage: {sys.argv[0]} <docs_source> <docs_build> <base_url>", file=sys.stderr)
        return 2
    src = pathlib.Path(sys.argv[1])
    out = pathlib.Path(sys.argv[2])
    base = sys.argv[3].rstrip("/") + "/"
    index = (src / "llms.txt").read_text(encoding="utf-8")
    # The files name the site they are written for. A build for another
    # address names that one.
    written = re.search(r"^Documentation: (\S+)$", index, re.M).group(1)
    index = index.replace(written, base)
    full = full_text(src, index, base)
    robots = (src / "robots.txt").read_text(encoding="utf-8").replace(written, base)
    (out / "robots.txt").write_text(robots, encoding="utf-8")
    (out / "llms.txt").write_text(index, encoding="utf-8")
    (out / "llms-full.txt").write_text(full, encoding="utf-8")
    (out / "_headers").write_text(headers_text(), encoding="utf-8")
    skills_dir = out / ".well-known" / "agent-skills"
    skills_dir.mkdir(parents=True, exist_ok=True)
    skills = agent_skills_payload(base, index.encode("utf-8"), full.encode("utf-8"))
    (skills_dir / "index.json").write_text(
        json.dumps(skills, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    urls = []
    for html_file in sorted(out.rglob("*.html")):
        rel = html_file.relative_to(out).as_posix()
        if rel.startswith(("_sources/", "_static/")) or rel in ("search.html", "genindex.html"):
            continue
        urls.append(base + rel)
    urlset = ET.Element("urlset", xmlns="http://www.sitemaps.org/schemas/sitemap/0.9")
    for u in urls:
        url_el = ET.SubElement(urlset, "url")
        loc = ET.SubElement(url_el, "loc")
        loc.text = u
    ET.indent(urlset, space="  ")
    ET.ElementTree(urlset).write(out / "sitemap.xml", encoding="utf-8", xml_declaration=True)
    print(f"Staged SEO extras + agent-skills + sitemap.xml ({len(urls)} URLs) in {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
