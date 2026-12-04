// Inline a page's local stylesheets and scripts into one HTML file, for previewing a page in
// tools that cannot load relative files. Not used by the site itself.
//   node site/tools/inline.mjs site/examples/<slug>/index.html <out.html>
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";

const [page, out] = process.argv.slice(2);
if (!page || !out) {
  console.error("usage: node site/tools/inline.mjs <page.html> <out.html>");
  process.exit(2);
}
const base = dirname(resolve(page));
const local = (href) => !/^([a-z]+:)?\/\//i.test(href) && !href.startsWith("data:");
let html = readFileSync(page, "utf8");
html = html.replace(/<link\b[^>]*rel=["']stylesheet["'][^>]*>/gi, (tag) => {
  const href = (tag.match(/href=["']([^"']+)["']/i) || [])[1];
  return href && local(href) ? `<style>\n${readFileSync(resolve(base, href), "utf8")}\n</style>` : tag;
});
html = html.replace(/<script\b([^>]*)\bsrc=["']([^"']+)["']([^>]*)><\/script>/gi, (tag, a, src, b) =>
  // "</script" inside an inlined script would end it early: write it as "<\/script".
  local(src) ? `<script${a}${b}>\n${readFileSync(resolve(base, src), "utf8").replace(/<\/script/gi, "<\\/script")}\n</script>` : tag,
);
writeFileSync(out, html);
console.log(`${out}: ${(html.length / 1024).toFixed(0)} KB`);
