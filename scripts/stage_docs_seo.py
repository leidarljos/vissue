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
        "  Strict-Transport-Security: max-age=31536000; includeSubDomains; preload\n"
        "  X-Content-Type-Options: nosniff\n"
        "  Referrer-Policy: strict-origin-when-cross-origin\n"
        "  Cross-Origin-Opener-Policy: same-origin\n"
        "  Cross-Origin-Resource-Policy: same-origin\n"
        "  Permissions-Policy: accelerometer=(), camera=(), geolocation=(), gyroscope=(), magnetometer=(), microphone=(), payment=(), usb=()\n"
        "  Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' https://antics-api.turtletech.us https://snapper.turtletech.us https://app.snapper.turtletech.us https://cdn.jsdelivr.net; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; font-src 'self' data: https://cdn.jsdelivr.net; connect-src 'self' https://antics-api.turtletech.us https://snapper.turtletech.us https://app.snapper.turtletech.us https://cdn.jsdelivr.net; base-uri 'self'; form-action 'self'; object-src 'none'; frame-ancestors 'none'\n"
        "  Content-Signal: ai-train=yes, search=yes, ai-input=yes\n"
        "  No-Vary-Search: params\n"
        "  Vary: Accept\n"
        f"  Link: {link}\n\n"
        "/_static/fonts/*\n"
        "  Cache-Control: public, max-age=31536000, immutable\n\n"
        "/llms.txt\n"
        "  Content-Type: text/markdown; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  ! Cross-Origin-Resource-Policy\n"
        "  Cross-Origin-Resource-Policy: cross-origin\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/llms-full.txt\n"
        "  Content-Type: text/markdown; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  ! Cross-Origin-Resource-Policy\n"
        "  Cross-Origin-Resource-Policy: cross-origin\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/.well-known/agent-skills/index.json\n"
        "  Content-Type: application/json; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  ! Cross-Origin-Resource-Policy\n"
        "  Cross-Origin-Resource-Policy: cross-origin\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/.well-known/agent-skills/vissue-docs/SKILL.md\n"
        "  Content-Type: text/markdown; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  ! Cross-Origin-Resource-Policy\n"
        "  Cross-Origin-Resource-Policy: cross-origin\n"
        "  Cache-Control: public, max-age=3600\n\n"
        "/.well-known/security.txt\n"
        "  Content-Type: text/plain; charset=utf-8\n"
        "  Access-Control-Allow-Origin: *\n"
        "  ! Cross-Origin-Resource-Policy\n"
        "  Cross-Origin-Resource-Policy: cross-origin\n"
        "  Cache-Control: public, max-age=3600\n"
    )


def routes_payload() -> dict[str, object]:
    return {
        "version": 1,
        "include": ["/", "/index.html", "/.well-known/*"],
        "exclude": [
            "/.well-known/security.txt",
            "/.well-known/api-catalog",
            "/.well-known/agent-skills/*",
        ],
    }


def signed_security_txt(base: str) -> str:
    canonical = f"{base.rstrip('/')}/.well-known/security.txt"
    if canonical == "https://vissue.rgoswami.me/.well-known/security.txt":
        return (
            "-----BEGIN PGP SIGNED MESSAGE-----\n"
            "Hash: SHA512\n"
            "\n"
            "Contact: mailto:rgoswami@ieee.org\n"
            "Expires: 2027-12-31T23:59:59Z\n"
            "Encryption: openpgp4fpr:74b1f67d8e43a94a755407689ccce36402cb49a6\n"
            "Preferred-Languages: en\n"
            "Canonical: https://vissue.rgoswami.me/.well-known/security.txt\n"
            "\n"
            "-----BEGIN PGP SIGNATURE-----\n"
            "\n"
            "iHUEARYKAB0WIQTLWnIjE7Jxfx+YNxaG0nKo6W94UwUCazcYogAKCRCG0nKo6W94\n"
            "U0t7AP0aVzK4NAzzhm42d48tj0u3u6SUOdI1VEMtetpjTdYAzQEArqjD8/psRzkn\n"
            "BJff3CrO3gzHfdqLs2feUtkAdT2BWAI=\n"
            "=chN9\n"
            "-----END PGP SIGNATURE-----\n"
        )
    if canonical == "https://leidarljos.github.io/vissue/.well-known/security.txt":
        return (
            "-----BEGIN PGP SIGNED MESSAGE-----\n"
            "Hash: SHA512\n"
            "\n"
            "Contact: mailto:rgoswami@ieee.org\n"
            "Expires: 2027-12-31T23:59:59Z\n"
            "Encryption: openpgp4fpr:74b1f67d8e43a94a755407689ccce36402cb49a6\n"
            "Preferred-Languages: en\n"
            "Canonical: https://leidarljos.github.io/vissue/.well-known/security.txt\n"
            "\n"
            "-----BEGIN PGP SIGNATURE-----\n"
            "\n"
            "iHUEARYKAB0WIQTLWnIjE7Jxfx+YNxaG0nKo6W94UwUCazcYogAKCRCG0nKo6W94\n"
            "U/0SAQC2scIIp6jfxkcU7QF8Ej5onJlIg/h280bAkGj38sQwwAEA4K6fikyJIEED\n"
            "QID787RKXgHqTwAxVVPeZPabYwxRMQY=\n"
            "=hsG5\n"
            "-----END PGP SIGNATURE-----\n"
        )
    return "\n".join(
        [
            "Contact: mailto:rgoswami@ieee.org",
            "Expires: 2027-12-31T23:59:59Z",
            "Encryption: openpgp4fpr:74b1f67d8e43a94a755407689ccce36402cb49a6",
            "Preferred-Languages: en",
            f"Canonical: {canonical}",
            "",
        ]
    )


def skill_markdown(base: str) -> str:
    base_url = base.rstrip("/")
    return "\n".join(
        [
            "---",
            "name: vissue-docs",
            "description: Look up vissue org-mode issue tracker CLI commands, workflow conventions, and documentation.",
            "version: 1.0.0",
            "---",
            "",
            "# vissue Documentation Guide",
            "",
            "Use this skill when working with the vissue org-mode issue tracker CLI and tracker file format.",
            "",
            "## Discovery endpoints",
            "",
            f"- Concise guide: `{base_url}/llms.txt`",
            f"- Full manual: `{base_url}/llms-full.txt`",
            f"- Security contact (RFC 9116): `{base_url}/.well-known/security.txt`",
            f"- XML sitemap: `{base_url}/sitemap.xml`",
            "",
            "## Content negotiation",
            "",
            f"Request public pages on `{base_url}/` with `Accept: text/markdown` to receive Markdown with `x-markdown-tokens`, `Vary: Accept`, `Content-Signal`, and RFC 8288 `Link` headers.",
            "",
        ]
    )


def agent_skills_payload(base: str, skill_bytes: bytes) -> dict[str, object]:
    base_url = base.rstrip("/")
    return {
        "$schema": "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
        "skills": [
            {
                "name": "vissue-docs",
                "type": "skill-md",
                "description": (
                    "Look up vissue org-mode issue tracker CLI commands, "
                    "workflow conventions, and documentation."
                ),
                "url": f"{base_url}/.well-known/agent-skills/vissue-docs/SKILL.md",
                "digest": f"sha256:{hashlib.sha256(skill_bytes).hexdigest()}",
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
    (out / ".nojekyll").write_text("", encoding="utf-8")
    (out / "robots.txt").write_text(robots, encoding="utf-8")
    (out / "llms.txt").write_text(index, encoding="utf-8")
    (out / "llms-full.txt").write_text(full, encoding="utf-8")
    (out / "_headers").write_text(headers_text(), encoding="utf-8")
    (out / "_routes.json").write_text(
        json.dumps(routes_payload(), indent=2) + "\n",
        encoding="utf-8",
    )
    skills_dir = out / ".well-known" / "agent-skills"
    skill_dir = skills_dir / "vissue-docs"
    skill_dir.mkdir(parents=True, exist_ok=True)
    skill_body = skill_markdown(base)
    skill_path = skill_dir / "SKILL.md"
    skill_path.write_text(skill_body, encoding="utf-8")
    skills = agent_skills_payload(base, skill_path.read_bytes())
    (skills_dir / "index.json").write_text(
        json.dumps(skills, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    (out / ".well-known" / "security.txt").write_text(
        signed_security_txt(base),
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
