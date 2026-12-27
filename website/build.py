"""Build from trusted repository Markdown and local assets."""
from pathlib import Path
from shutil import copy, copytree, rmtree
from string import Template

import markdown

site = Path(__file__).resolve().parent
root = site.parent
out = site / "public"
repo = "https://github.com/ocdi/onedrive-fuse"
if out.exists():
    rmtree(out)
copytree(site / "static", out)
for state in ("cloud", "pinned", "downloaded"):
    copy(root / f"nautilus/icons/onedrive-fuse-{state}.svg", out / f"{state}.svg")

layout = Template((site / "layout.html").read_text())


def page(slug, title, content):
    html = layout.substitute(title=title, repo=repo, content=content, slug=slug)
    (out / f"{slug}.html").write_text(html)


page("index", "OneDrive Fuse — OneDrive for Linux", (site / "home.html").read_text())
for slug, title in {
    "download": "Download",
    "docs": "Documentation",
    "support": "Support",
    "privacy": "Privacy policy",
    "terms": "Terms of use",
    "404": "Page not found",
}.items():
    source = root / "PRIVACY.md" if slug == "privacy" else site / f"{slug}.md"
    body = markdown.markdown(source.read_text())
    body = body.replace('href="docs/', f'href="{repo}/blob/main/docs/')
    page(slug, f"{title} · OneDrive Fuse", f"<article>{body}</article>")
