// Screenshot every example (light and dark) into site/assets/thumbs/ for the gallery cards.
// Needs a local Chrome or Chromium; set CHROME to its path if it is not found.
//   node site/tools/thumbs.mjs            (all examples)
//   node site/tools/thumbs.mjs <slug>...  (some)
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const site = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const out = join(site, "assets", "thumbs");
mkdirSync(out, { recursive: true });

const chrome = [
  process.env.CHROME,
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/usr/bin/chromium",
  "/usr/bin/google-chrome",
].find((p) => p && existsSync(p));
if (!chrome) {
  console.error("No Chrome found; set CHROME.");
  process.exit(2);
}

const slugs = process.argv.slice(2).length
  ? process.argv.slice(2)
  : readdirSync(join(site, "examples")).filter((d) => existsSync(join(site, "examples", d, "index.html")));
const profile = mkdtempSync(join(tmpdir(), "kumo-thumbs-"));
for (const slug of slugs) {
  const url = pathToFileURL(join(site, "examples", slug, "index.html")).href + "?thumb";
  for (const [theme, scheme] of [["light", 1], ["dark", 0]]) {
    const png = join(out, `${slug}-${theme}.png`);
    execFileSync(chrome, [
      "--headless=new", "--disable-gpu", "--hide-scrollbars", `--user-data-dir=${profile}`,
      "--window-size=1280,800", "--force-device-scale-factor=0.5", "--virtual-time-budget=5000",
      `--blink-settings=preferredColorScheme=${scheme}`, `--screenshot=${png}`, url,
    ], { stdio: "ignore" });
    console.log(png);
  }
}
rmSync(profile, { recursive: true, force: true });
