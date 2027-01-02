# Project website

Run from the repository root with Python 3.10+:

```sh
python3 -m venv website/.venv
website/.venv/bin/pip install -r website/requirements.txt
website/.venv/bin/python website/build.py
npx wrangler@4 dev --config website/wrangler.jsonc
```

The build replaces `website/public/`. Edit `PRIVACY.md` at the repository
root for the client policy. The other pages and template live here.
The site shares its ribbon cloud icon with the desktop app (`gui/pilvora.svg`).
The OCDI footer mark and aurora background live in `website/static/`.
The illustration uses fictional files and the project's Nautilus emblems.
The homepage screenshots (`static/profiles.png` and `static/download.png`)
show the GTK windows with fictional profiles and transfer data. Refresh both the
light and `-dark.png` versions with the same disposable fixtures in GTK’s
Adwaita and Adwaita:dark themes. The site follows the system color scheme.
Edit the comparison and walkthroughs in `docs/compare.md`, `docs/compatibility.md`,
`docs/files-on-demand.md` and `docs/sharepoint-linux.md`. The build publishes
these at their filenames without `.md` and links other guides to GitHub main.
The benchmarks page shares `benchmarks/README.md` with the repository.
It also generates canonical URLs, social previews, `robots.txt` and a sitemap.

After a release, update `docs/compatibility.md` and `benchmarks/README.md`
with any newly verified results. Keep the tested version, environment and
limitations with each result, then rebuild the site from those guides.

## Cloudflare Workers Builds

Connect this repository in Workers & Pages, choose `main` as the production
branch and keep the repository root as the build directory. Use the Worker
name `onedrive-fuse` and these commands:

- Build: `python3 -m pip install --target .site-deps -r website/requirements.txt && PYTHONPATH=.site-deps python3 website/build.py`
- Deploy: `npx wrangler@4 deploy --config website/wrangler.jsonc`

Keep the existing Worker name to retain its deployment history and domain bindings.
`worker.js` redirects the old hostname to Pilvora and serves `website/public/` on the new one. The deployment account must manage
the active `ocdi.au` zone. Check for conflicting DNS records before deploying.
Wrangler attaches `pilvora.ocdi.au` as a custom domain on deployment;
Cloudflare provisions DNS and TLS. The workers.dev and preview URLs are disabled.

After building, validate locally without changing DNS or publishing:

```sh
npx wrangler@4 deploy --dry-run --config website/wrangler.jsonc
```

After deployment, check that `https://onedrive-fuse.ocdi.au/download` redirects
to `https://pilvora.ocdi.au/download`. Also verify `https://pilvora.ocdi.au/`, `/privacy`,
`/terms` and an unknown path over HTTPS. Open `/docs` and follow the links to
`/compatibility` and `/benchmarks`. Both guides should return HTTP 200.
Keep analytics and third-party
script injection disabled. The site needs no Microsoft credentials and
does not handle OAuth callbacks.
