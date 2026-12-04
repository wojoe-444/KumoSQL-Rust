# KumoSQL examples site

This is the GitHub Pages site at <https://wojoe-444.github.io/KumoSQL-Rust/>. It is a gallery of ways to visualize KumoSQL output. Every example uses the same real project: [monorail-default-company](https://github.com/wojoe-444/monorail-default-company), the Dataform warehouse of the fictional MonoRail Transit company.

The examples are mockups of presentation. The data in them is real KumoSQL output.

## Layout

| Path | What it is |
| --- | --- |
| `index.html` | The gallery. |
| `examples/<slug>/` | One example per folder: `index.html` plus any page script. |
| `data/*.js` | KumoSQL output for the project. See [`data/README.md`](data/README.md). |
| `assets/site.css`, `assets/kumo.js` | Shared styles, light and dark, plus naming and color helpers. |
| `assets/thumbs/` | Card thumbnails, made by `tools/thumbs.mjs`. |
| `tools/` | `inline.mjs` inlines a page's local files for previewing. `thumbs.mjs` screenshots the examples. Neither is used by the site itself. |

The site is static: plain HTML, CSS and JavaScript with no build step. No page makes a network request. There are no web fonts, CDNs or analytics, and the data loads through `<script>` tags, so pages also work when opened from disk.

## Updating

1. Regenerate the data from a checkout of monorail-default-company:

   ```sh
   MONORAIL_DIR=../monorail-default-company cargo test -p kumosql-mcp --test site_data -- --ignored
   ```

2. Refresh the thumbnails if the pages changed: `node site/tools/thumbs.mjs`. It needs a local Chrome.
3. Merge to `main`. `.github/workflows/pages.yml` publishes `site/` whenever it changes.
