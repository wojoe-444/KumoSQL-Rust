/* KumoSQL examples: shared helpers. No dependencies, no network requests.
 *
 * Load after the data files a page needs:
 *   <script src="../../data/project.js"></script>   (always: names, graph, provenance)
 *   <script src="../../data/lineage.js"></script>   (as needed)
 *   <script src="../../assets/kumo.js"></script>
 *
 * Kumo.chrome()            adds the site bar and the provenance footer (runs automatically
 *                          on pages whose <body> has data-kumo-page).
 * Kumo.short(key)          "monorail-sample.finance_reporting_company_dev.budget_variance"
 *                          -> "finance_reporting.budget_variance" (drops project and the
 *                          "_company_dev" dataset suffix the project compiles with)
 * Kumo.table(key)          -> "budget_variance"
 * Kumo.dataset(key)        -> "finance_reporting" (suffix dropped)
 * Kumo.isSource(key)       true for declared sources (BigQuery inputs the project reads)
 * Kumo.datasets()          every dataset, sources first then models, in a stable order
 * Kumo.datasetColor(ds)    "var(--ds-N)" for a dataset name or a table key
 * Kumo.transformColor(t)   "var(--t-...)" for a lineage transform name
 * Kumo.severityColor(s)    "var(--s-...)" for an impact severity
 * Kumo.layer(key)          0 for sources, else 1 + the deepest layer of its inputs
 * Kumo.el(tag, attrs, ...children)   tiny DOM builder; Kumo.svg(tag, attrs, ...children) for SVG
 * Kumo.esc(text)           HTML-escape
 */
(function () {
  "use strict";
  const K = (window.KUMO = window.KUMO || {});
  const P = K.project || { models: {}, sources: {}, upstream: {}, downstream: {} };
  const SUFFIX = "_company_dev";

  function parts(key) {
    const bits = String(key).split(".");
    if (bits.length >= 3) return { project: bits[0], dataset: bits[1], table: bits.slice(2).join(".") };
    if (bits.length === 2) return { project: "", dataset: bits[0], table: bits[1] };
    return { project: "", dataset: "", table: bits[0] };
  }
  function dataset(key) {
    const d = key.includes(".") ? parts(key).dataset : key;
    return d.endsWith(SUFFIX) ? d.slice(0, -SUFFIX.length) : d;
  }
  function table(key) { return parts(key).table; }
  function short(key) {
    const d = dataset(key);
    return d ? d + "." + table(key) : table(key);
  }
  function isSource(key) { return Object.prototype.hasOwnProperty.call(P.sources, key); }

  let dsOrder = null;
  function datasets() {
    if (dsOrder) return dsOrder;
    const src = [...new Set(Object.keys(P.sources).map(dataset))].sort();
    const mod = [];
    for (const k of P.topological_order || Object.keys(P.models)) {
      if (!P.models[k]) continue;
      const d = dataset(k);
      if (!mod.includes(d) && !src.includes(d)) mod.push(d);
    }
    for (const k of Object.keys(P.models)) { const d = dataset(k); if (!mod.includes(d) && !src.includes(d)) mod.push(d); }
    dsOrder = src.concat(mod);
    return dsOrder;
  }
  function datasetColor(dsOrKey) {
    const d = String(dsOrKey).includes(".") ? dataset(dsOrKey) : dataset(String(dsOrKey));
    const i = datasets().indexOf(d);
    return "var(--ds-" + ((i < 0 ? 9 : i % 14) + 1) + ")";
  }
  const T = {
    passthrough: "--t-pass", rename: "--t-rename", renamed: "--t-rename", computed: "--t-computed",
    expression: "--t-computed", aggregated: "--t-agg", aggregate: "--t-agg", windowed: "--t-window",
    window: "--t-window", literal: "--t-literal", union: "--t-union", unknown: "--t-unk",
  };
  function transformColor(t) { return "var(" + (T[String(t || "unknown").toLowerCase()] || "--t-unk") + ")"; }
  const S = {
    breaks: "--s-breaks", changes_values: "--s-changes", changesvalues: "--s-changes",
    may_change_behavior: "--s-maybe", maychangebehavior: "--s-maybe", breaks_indirectly: "--s-indirect",
    breaksindirectly: "--s-indirect",
  };
  function severityColor(s) { return "var(" + (S[String(s || "").toLowerCase()] || "--s-maybe") + ")"; }

  const layers = {};
  function layer(key) {
    if (key in layers) return layers[key];
    layers[key] = 0; // cycle guard
    const ups = (P.upstream && P.upstream[key]) || [];
    let d = isSource(key) || !P.models[key] ? 0 : 1;
    for (const u of ups) d = Math.max(d, layer(u) + 1);
    layers[key] = d;
    return d;
  }

  function esc(s) {
    return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  }
  function build(ns) {
    return function (tag, attrs, ...children) {
      const node = ns ? document.createElementNS(ns, tag) : document.createElement(tag);
      for (const [k, v] of Object.entries(attrs || {})) {
        if (v == null || v === false) continue;
        if (k.startsWith("on") && typeof v === "function") node.addEventListener(k.slice(2), v);
        else if (k === "text") node.textContent = v;
        else if (k === "html") node.innerHTML = v;
        else node.setAttribute(k, v === true ? "" : v);
      }
      for (const c of children.flat()) if (c != null && c !== false) node.append(c instanceof Node ? c : document.createTextNode(String(c)));
      return node;
    };
  }

  function applyTheme(t) {
    if (t === "light" || t === "dark") document.documentElement.setAttribute("data-theme", t);
    else document.documentElement.removeAttribute("data-theme");
  }
  let saved = null;
  try { saved = localStorage.getItem("kumo-theme"); } catch (e) { /* storage off */ }
  applyTheme(saved);
  // ?thumb hides the page head for the gallery card screenshots (tools/thumbs.mjs).
  if (/[?&]thumb(=|&|$)/.test(location.search)) document.documentElement.classList.add("thumb");

  function chrome() {
    if (document.querySelector(".sitebar")) return;
    const root = document.body.getAttribute("data-root") || "../../";
    const title = document.body.getAttribute("data-title") || document.title.replace(/ · KumoSQL examples$/, "");
    const bar = document.createElement("div");
    bar.className = "sitebar";
    bar.innerHTML =
      '<div class="wrap wide"><a class="brand" href="' + root + 'index.html">KumoSQL examples</a>' +
      (root === "./" ? "" : '<span class="crumb">/ ' + esc(title) + "</span>") +
      '<span class="spacer"></span><button class="theme" type="button" aria-label="Switch theme">Theme: auto</button></div>';
    document.body.prepend(bar);
    const btn = bar.querySelector(".theme");
    const label = () => { btn.textContent = "Theme: " + (document.documentElement.getAttribute("data-theme") || "auto"); };
    label();
    btn.addEventListener("click", () => {
      const cur = document.documentElement.getAttribute("data-theme");
      const next = cur === null ? "light" : cur === "light" ? "dark" : null;
      applyTheme(next);
      try { next ? localStorage.setItem("kumo-theme", next) : localStorage.removeItem("kumo-theme"); } catch (e) { /* storage off */ }
      label();
      window.dispatchEvent(new CustomEvent("kumo-theme"));
    });
    const foot = document.createElement("footer");
    foot.className = "sitefoot";
    const sc = (P.source_commit || "").slice(0, 7);
    const kc = (P.kumosql_commit || "").slice(0, 7);
    foot.innerHTML =
      '<div class="wrap wide">Data: KumoSQL ' + esc(P.kumosql_version || "") + (kc ? " (" + esc(kc) + ")" : "") +
      ' run on <a href="' + esc(P.source_repo || "#") + '">monorail-default-company</a>' + (sc ? " @ " + esc(sc) : "") +
      ", the Dataform project of the fictional MonoRail Transit company. Static analysis of the SQL only: no warehouse was queried, and this page makes no network requests. " +
      'Generated by <code>crates/kumosql-mcp/tests/site_data.rs</code>.</div>';
    document.body.append(foot);
  }

  window.Kumo = {
    data: K, project: P, parts, dataset, table, short, isSource, datasets, datasetColor,
    transformColor, severityColor, layer, esc, el: build(null), svg: build("http://www.w3.org/2000/svg"), chrome,
  };
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => { if (document.body.hasAttribute("data-kumo-page")) chrome(); });
  } else if (document.body && document.body.hasAttribute("data-kumo-page")) chrome();
})();
