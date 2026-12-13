#!/usr/bin/env python3
"""Stage robots.txt, llms.txt, llms-full.txt, and deterministic sitemap.xml into built HTML dir."""
from __future__ import annotations

import pathlib
import shutil
import sys
import xml.etree.ElementTree as ET


def main() -> int:
    if len(sys.argv) != 4:
        print(f"usage: {sys.argv[0]} <docs_source> <docs_build> <base_url>", file=sys.stderr)
        return 2
    src = pathlib.Path(sys.argv[1])
    out = pathlib.Path(sys.argv[2])
    base = sys.argv[3].rstrip("/") + "/"
    for name in ("robots.txt", "llms.txt", "llms-full.txt"):
        f = src / name
        if f.is_file():
            text = f.read_text(encoding="utf-8")
            default_base = "https://leidarljos.github.io/vissue/"
            if base != default_base and default_base in text:
                text = text.replace(default_base, base)
            (out / name).write_text(text, encoding="utf-8")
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
