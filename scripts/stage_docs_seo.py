#!/usr/bin/env python3
"""Stage robots.txt, llms.txt, llms-full.txt and sitemap.xml into the built HTML."""
from __future__ import annotations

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
    robots = (src / "robots.txt").read_text(encoding="utf-8").replace(written, base)
    (out / "robots.txt").write_text(robots, encoding="utf-8")
    (out / "llms.txt").write_text(index, encoding="utf-8")
    (out / "llms-full.txt").write_text(full_text(src, index, base), encoding="utf-8")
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
    print(f"Staged SEO extras + sitemap.xml ({len(urls)} URLs) in {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
