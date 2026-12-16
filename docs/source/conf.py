"""Sphinx configuration for the vissue project site (Shibuya theme)."""

from __future__ import annotations

import os
import sys
from pathlib import Path

_DOCS = Path(__file__).resolve().parent
_ROOT = _DOCS.parent.parent
sys.path.insert(0, str(_DOCS / "_ext"))
sys.path.insert(0, str(_ROOT / "scripts"))
_SIBLING_SPHINX_OOKCITE = (
    _ROOT.parents[1] / "TurtleTech-ehf" / "ookcite-ssg" / "packages" / "sphinx-ookcite" / "src"
)
if _SIBLING_SPHINX_OOKCITE.is_dir():
    sys.path.insert(0, str(_SIBLING_SPHINX_OOKCITE))

import versions  # noqa: E402

project = "vissue"
copyright = "2026, Rohit Goswami"
author = "Rohit Goswami"
release = versions.version()
version = versions.minor()

extensions = [
    "sphinx.ext.mathjax",
    "sphinx_copybutton",
    "site_meta",
    "sphinx_ookcite",
]

ookcite_collections = {
    "dag": "Jtd6OVj5WL6W",
    "surface": "Jhs4BKqzRkP-",
}

templates_path = ["_templates"]
exclude_patterns: list[str] = []

html_theme = "shibuya"
html_static_path = ["_static"]
html_baseurl = os.environ.get("SPHINX_BASEURL", "https://leidarljos.github.io/vissue/")
html_favicon = "_static/favicon.svg"
html_logo = "_static/mark.svg"
html_title = "vissue"
html_css_files = ["custom.css"]

html_context = {
    "source_type": "github",
    "source_user": "leidarljos",
    "source_repo": "vissue",
    "source_version": "main",
    "source_docs_path": "/docs/source/",
}

html_theme_options = {
    "accent_color": "gold",
    "color_mode": "auto",
    "dark_code": True,
    "open_in_chatgpt": False,
    "open_in_claude": False,
    "github_url": "https://github.com/leidarljos/vissue",
    "nav_links": [
        {"title": "Get started", "url": "getting-started"},
        {"title": "How-to", "url": "howto"},
        {"title": "Harness", "url": "harness"},
        {"title": "Reference", "url": "reference"},
        {"title": "Control", "url": "control"},
        {"title": "Explanation", "url": "explanation"},
        {"title": "Emacs", "url": "emacs"},
        {"title": "Search", "url": "search"},
    ],
}

# Offline builds must not reach for an inventory.
intersphinx_mapping: dict = {}

copybutton_prompt_text = r"\$ "
copybutton_prompt_is_regexp = True
