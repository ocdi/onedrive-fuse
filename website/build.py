"""Build from trusted repository Markdown and local assets."""
from html import escape, unescape
from pathlib import Path
import re
from shutil import copy, copytree, rmtree
from string import Template

import markdown

site = Path(__file__).resolve().parent
root = site.parent
out = site / "public"
repo = "https://github.com/ocdi/pilvora"
origin = "https://pilvora.ocdi.au"
if out.exists():
    rmtree(out)
copytree(site / "static", out)
copy(root / "gui/pilvora.svg", out / "logo.svg")
for state in ("cloud", "pinned", "downloaded"):
    copy(root / f"nautilus/icons/pilvora-{state}.svg", out / f"{state}.svg")

layout = Template((site / "layout.html").read_text())


descriptions = {
    "index": "Mount OneDrive or SharePoint on Linux, open files on demand and pin folders for offline access with this open-source client.",
    "download": "Install Pilvora on Ubuntu, Debian, Fedora or Arch Linux. Verify your x86_64 or aarch64 package and start read-only.",
    "docs": "Connect a Microsoft account and manage offline files in GNOME Files or KDE Dolphin.",
    "support": "Get help with Pilvora and report problems safely.",
    "privacy": "Learn what Pilvora stores locally and sends to Microsoft.",
    "terms": "Read the terms for using Pilvora.",
    "404": "Find Pilvora downloads and documentation.",
    "release-notes": "See what changed in Pilvora and how to upgrade from earlier versions or move from OneDrive Fuse.",
    "files-on-demand": "Pin a folder, check download progress and test offline access before you travel.",
    "sharepoint-linux": "Find your SharePoint site URL and mount a document library with a work or school account.",
    "compare": "Compare Pilvora, onedriver, rclone, abraunegg/onedrive and Insync for offline access, file caching and local sync on Linux.",
    "compatibility": "See how Git, LibreOffice, ONLYOFFICE and other Linux apps work with OneDrive. Check Git performance and learn how to avoid spreadsheet conflicts.",
    "benchmarks": "Reproduce local Pilvora filesystem benchmarks and see which reads fetch file contents.",
}
urls = []


def page(slug, title, content):
    if slug == "404":
        canonical = '<meta name="robots" content="noindex">'
    else:
        url = origin + ("/" if slug == "index" else f"/{slug}")
        urls.append(url)
        canonical = f'<link rel="canonical" href="{url}">\n  <meta property="og:url" content="{url}">'
    html = layout.substitute(
        title=escape(title), description=escape(descriptions[slug]), canonical=canonical,
        origin=origin, repo=repo, content=content, slug=slug,
    )
    (out / f"{slug}.html").write_text(html)


page("index", "OneDrive and SharePoint for Linux · Pilvora", (site / "home.html").read_text())
for slug, title in {
    "download": "Download for Linux",
    "docs": "Documentation",
    "support": "Support",
    "privacy": "Privacy policy",
    "terms": "Terms of use",
    "404": "Page not found",
}.items():
    source = root / "PRIVACY.md" if slug == "privacy" else site / f"{slug}.md"
    body = markdown.markdown(source.read_text())
    body = body.replace('href="docs/', f'href="{repo}/blob/main/docs/')
    page(slug, f"{title} · Pilvora", f"<article>{body}</article>")

# Share walkthroughs with the repository and keep other guides on GitHub.
guides = ("release-notes", "files-on-demand", "sharepoint-linux", "compare", "compatibility", "benchmarks")
(out / "images").mkdir()
for state in ("online", "pinned"):
    copy(root / f"docs/images/dolphin-{state}.png", out / "images")


def guide_link(match):
    name = match[1]
    path = f"/{name}" if name in guides else f"{repo}/blob/main/docs/{name}.md"
    return f'href="{path}'


def wrap_guide_tables(body, title):
    label = escape(title)

    def wrap(match):
        nonlocal label
        heading = match[1]
        if heading is not None:
            label = escape(unescape(re.sub(r"<[^>]*>", "", heading)))
            return match[0]
        return f'<div class="matrix" role="region" aria-label="{label}" tabindex="0">{match[0]}</div>'

    return re.sub(r"<h[1-6](?: [^>]*)?>(.*?)</h[1-6]>|<table>.*?</table>", wrap, body, flags=re.S)


for slug in guides:
    guide = "benchmarks/README.md" if slug == "benchmarks" else f"docs/{slug}.md"
    source = (root / guide).read_text()
    title = source.splitlines()[0].removeprefix("# ")
    body = markdown.markdown(source, extensions=["tables", "toc"]).replace('src="images/', 'src="/images/')
    body = wrap_guide_tables(body, title)
    body = re.sub(r'href="([\w-]+)\.md(?=["#])', guide_link, body)
    page(slug, f"{title} · Pilvora", f"<article>{body}</article>")

entries = "".join(f"  <url><loc>{url}</loc></url>\n" for url in urls)
(out / "sitemap.xml").write_text(
    f'<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n{entries}</urlset>\n'
)
(out / "robots.txt").write_text(f"User-agent: *\nAllow: /\nSitemap: {origin}/sitemap.xml\n")
