/* Example 16: Data catalog. */
(function () {
  "use strict";
  const Ku = window.Kumo, K = window.KUMO, P = K.project, T = K.tables, TK = window.TK;
  const el = Ku.el, esc = Ku.esc;

  const GRAIN_COLOR = { derived: "var(--g-derived)", declared: "var(--g-declared)", unknown: "var(--g-unknown)" };
  const REASON_TEXT = {
    source_without_grain: "reads a table the project does not define, so no key is known",
    union_mixed_grain: "a UNION of branches with different keys",
    fan_out_join: "a join can multiply rows",
    unresolved_column: "the column could not be resolved",
    ambiguous_column: "the column name matches several inputs",
  };
  const reasonCode = (r) => String(r || "").split(":")[0].trim();

  /* ---- build one record per table ---- */
  const topo = P.topological_order || [];
  const dsIdx = (k) => Ku.datasets().indexOf(Ku.dataset(k));
  const order = TK.allTables().sort((a, b) => (Ku.isSource(a) - Ku.isSource(b)) || Ku.layer(a) - Ku.layer(b) || dsIdx(a) - dsIdx(b) || topo.indexOf(a) - topo.indexOf(b) || a.localeCompare(b));

  const recs = order.map((key, idx) => {
    const isSrc = Ku.isSource(key);
    const m = P.models[key], s = P.sources[key];
    const d = T.describe[key] || {};
    const prof = T.profiles[key];
    const role = T.roles[key] || { role: "unknown", confidence: "low" };
    let grain;
    if (prof) grain = { status: prof.grain.status, keys: prof.grain.keys || [], reason: prof.grain.reason, origin: d.grain_origin || null };
    else if (d.grain_status === "declared") grain = { status: "declared", keys: d.grain || [], reason: null, origin: d.grain_origin };
    else grain = { status: "unknown", keys: [], reason: "not defined in the project", origin: null };
    const cols = TK.columnsOf(key);
    const docs = (P.column_docs && P.column_docs[key]) || {};
    return {
      key, idx, isSrc, name: Ku.table(key), short: Ku.short(key), ds: Ku.dataset(key),
      kind: isSrc ? "source" : m.kind,
      description: m ? m.description || "" : "",
      tags: m ? m.tags || [] : [],
      path: m ? m.path : null,
      role, grain, cols, docs, d, prof,
      reads: (P.upstream[key] || []).length,
      readBy: (P.downstream[key] || []).length,
    };
  });
  const byKey = Object.fromEntries(recs.map((r) => [r.key, r]));

  /* ---- stats ---- */
  const nModels = recs.filter((r) => !r.isSrc).length;
  const derived = recs.filter((r) => r.grain.status === "derived").length;
  const modelCols = recs.filter((r) => !r.isSrc).reduce((s, r) => s + r.cols.length, 0);
  const unread = recs.filter((r) => r.isSrc && r.readBy === 0).length;
  const statsEl = document.getElementById("stats");
  const stat = (v, k, small) => el("div", { class: "stat" }, el("div", { class: "v", html: esc(v) + (small ? "<small>" + esc(small) + "</small>" : "") }), el("div", { class: "k", text: k }));
  statsEl.append(
    stat(recs.length, "tables in the catalog"),
    stat(nModels, "models built by the project", recs.length - nModels + " sources"),
    stat(modelCols, "model columns"),
    stat(derived, "tables with a derived grain", "of " + nModels + " models"),
    stat(unread, "declared sources nothing reads"),
  );

  /* ---- facets ---- */
  const FACETS = [
    { id: "ds", title: "Dataset", get: (r) => r.ds, values: Ku.datasets(), dot: (v) => Ku.datasetColor(v) },
    { id: "kind", title: "Kind", get: (r) => r.kind, values: ["source", "view", "table", "incremental", "assertion", "operation"] },
    { id: "role", title: "Role", get: (r) => r.role.role, values: ["fact", "dimension", "bridge", "unknown"] },
    { id: "grain", title: "Grain status", get: (r) => r.grain.status, values: ["derived", "declared", "unknown"], sq: (v) => GRAIN_COLOR[v] },
  ];
  const sel = Object.fromEntries(FACETS.map((f) => [f.id, new Set()]));
  const facetsEl = document.getElementById("facets");
  const facetInputs = {};

  function buildFacets() {
    for (const f of FACETS) {
      const vals = f.values.filter((v) => recs.some((r) => f.get(r) === v));
      const box = el("div", { class: "facet", role: "group", "aria-label": f.title });
      const clear = el("button", { type: "button", text: "clear", hidden: true, onclick: () => { sel[f.id].clear(); vals.forEach((v) => (facetInputs[f.id + v].checked = false)); update(); } });
      box.append(el("h3", {}, el("span", { text: f.title }), clear));
      f.clearBtn = clear;
      for (const v of vals) {
        const id = "f-" + f.id + "-" + v;
        const inp = el("input", { type: "checkbox", id, value: v, onchange: (e) => { e.target.checked ? sel[f.id].add(v) : sel[f.id].delete(v); update(); } });
        facetInputs[f.id + v] = inp;
        const lab = el("label", { for: id }, inp);
        if (f.dot) lab.append(el("span", { class: "dot", style: "background:" + f.dot(v) }));
        if (f.sq) lab.append(el("span", { class: "dot", style: "border-radius:2px;background:" + f.sq(v) }));
        lab.append(el("span", { text: v }), el("span", { class: "n", "data-f": f.id, "data-v": v }));
        box.append(lab);
      }
      facetsEl.append(box);
    }
  }

  /* ---- search ---- */
  const qEl = document.getElementById("q");
  const sortEl = document.getElementById("sort");
  function searchHit(r, q) {
    if (!q) return { ok: true };
    const hay = [r.short, r.description, r.kind, r.role.role, (r.tags || []).join(" "), r.grain.keys.join(" ")].join(" ").toLowerCase();
    if (hay.includes(q)) return { ok: true };
    const colHit = r.cols.find((c) => c.toLowerCase().includes(q));
    if (colHit) return { ok: true, col: colHit, how: "column" };
    for (const c of r.cols) {
      const doc = r.docs[c] && r.docs[c].description;
      if (doc && doc.toLowerCase().includes(q)) return { ok: true, col: c, how: "column description" };
    }
    return { ok: false };
  }
  function mark(text, q) {
    const s = esc(text);
    if (!q) return s;
    const i = text.toLowerCase().indexOf(q);
    if (i < 0) return s;
    return esc(text.slice(0, i)) + "<mark>" + esc(text.slice(i, i + q.length)) + "</mark>" + esc(text.slice(i + q.length));
  }

  /* ---- rows ---- */
  const rowsEl = document.getElementById("rows");
  const countEl = document.getElementById("count");
  const noneEl = document.getElementById("none");

  function grainCell(g) {
    const sw = '<i style="background:' + GRAIN_COLOR[g.status] + '"></i>';
    if (g.keys.length) {
      return '<div class="gs">' + sw + esc(g.status) + '</div><div class="gk" style="margin-top:3px">' + g.keys.map((k) => "<code>" + esc(k) + "</code>").join("") + "</div>";
    }
    const why = REASON_TEXT[reasonCode(g.reason)] || g.reason || "";
    return '<div class="gs">' + sw + esc(g.status) + '</div><div class="rel" style="margin-top:2px;max-width:22ch">' + esc(why) + "</div>";
  }

  function update() {
    const q = qEl.value.trim().toLowerCase();
    const pass = (r, skip) => FACETS.every((f) => f.id === skip || !sel[f.id].size || sel[f.id].has(f.get(r)));
    const hits = new Map();
    for (const r of recs) { const h = searchHit(r, q); if (h.ok) hits.set(r.key, h); }
    // facet counts reflect the other facets and the search
    for (const f of FACETS) {
      f.clearBtn.hidden = !sel[f.id].size;
      for (const n of facetsEl.querySelectorAll('.n[data-f="' + f.id + '"]')) {
        const v = n.getAttribute("data-v");
        const c = recs.filter((r) => hits.has(r.key) && pass(r, f.id) && f.get(r) === v).length;
        n.textContent = c;
        n.parentElement.classList.toggle("zero", c === 0);
      }
    }
    let list = recs.filter((r) => hits.has(r.key) && pass(r));
    const s = sortEl.value;
    if (s === "name") list.sort((a, b) => a.short.localeCompare(b.short));
    else if (s === "readby") list.sort((a, b) => b.readBy - a.readBy || a.idx - b.idx);
    else if (s === "cols") list.sort((a, b) => b.cols.length - a.cols.length || a.idx - b.idx);
    rowsEl.replaceChildren();
    for (const r of list) {
      const h = hits.get(r.key);
      const tr = el("tr", { tabindex: 0, "aria-label": "Open " + r.short, onclick: () => open(r.key), onkeydown: (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); open(r.key); } } });
      const name = el("td", {}, el("div", { class: "tname" },
        el("span", { class: "dot", style: "background:" + Ku.datasetColor(r.ds) }),
        el("div", {}, el("span", { class: "ds", text: r.ds }), el("b", { html: mark(r.name, q).replace(/_/g, "_<wbr>") }),
          r.description ? el("div", { class: "desc", html: mark(r.description, q) }) : el("div", { class: "desc none", text: r.isSrc ? "Declared source; the declaration has no description" : "No description" }),
          h && h.col ? el("div", { class: "hit", html: "matches " + esc(h.how) + " <code>" + mark(h.col, q) + "</code>" }) : null)));
      const conf = r.role.confidence ? " · " + r.role.confidence : "";
      tr.append(
        name,
        el("td", { class: "c-kind" }, el("span", { class: "tag", text: r.kind })),
        el("td", { class: "c-role" }, el("span", { class: "tag", text: r.role.role + conf, title: r.role.reason || "" })),
        el("td", { class: "c-grain", html: grainCell(r.grain) }),
        el("td", { class: "num", "data-l": "cols", text: r.cols.length }),
        el("td", { class: "num", "data-l": "reads", text: r.reads }),
        el("td", { class: "num", "data-l": "read by", text: r.readBy }),
      );
      rowsEl.append(tr);
    }
    countEl.textContent = list.length === recs.length ? "All " + recs.length + " tables" : list.length + " of " + recs.length + " tables";
    noneEl.hidden = list.length > 0;
  }

  /* ---- drawer ---- */
  const drawer = document.getElementById("drawer");
  const backdrop = document.getElementById("backdrop");
  const dBody = document.getElementById("d-body");
  let lastFocus = null;

  function describeMeanings(r) {
    const out = {};
    for (const line of r.d.columns || []) {
      const i = line.indexOf(" = ");
      if (i < 0) continue;
      out[line.slice(0, i)] = line.slice(i + 3);
    }
    return out;
  }

  function tableButton(k) {
    return el("button", { type: "button", onclick: () => open(k), title: Ku.short(k) },
      el("span", { class: "dot", style: "background:" + Ku.datasetColor(k) }), Ku.short(k));
  }

  function open(key, fromHash) {
    const r = byKey[key];
    if (!r) return;
    if (!drawer.classList.contains("open")) lastFocus = document.activeElement;
    document.getElementById("d-eyebrow").innerHTML = '<span class="dot" style="background:' + Ku.datasetColor(r.ds) + '"></span> ' + esc(r.ds) + " · " + esc(r.kind);
    document.getElementById("d-title").textContent = r.name;
    dBody.replaceChildren();

    // summary
    const sum = el("section");
    if (r.d.answer) sum.append(el("p", { class: "muted small", style: "margin-bottom:10px", text: r.d.answer }));
    if (r.description) sum.append(el("p", { style: "margin-bottom:12px", text: r.description }));
    const kv = el("dl", { class: "kv" });
    const add = (k, v) => kv.append(el("dt", { text: k }), el("dd", {}, v));
    add("Table", el("code", { text: r.key }));
    if (r.path) add("File", el("code", { text: r.path }));
    if (r.tags.length) add("Tags", el("span", {}, r.tags.map((t) => el("span", { class: "tag", style: "margin-right:4px", text: t }))));
    const g = r.grain;
    const gd = el("div", { html: grainCell(g) });
    if (g.origin) gd.append(el("div", { class: "rel", style: "margin-top:3px", text: "Origin: " + g.origin }));
    else if (g.status === "unknown" && g.reason) gd.append(el("div", { class: "rel", style: "margin-top:3px", text: "KumoSQL reason: " + g.reason }));
    add("Grain", gd);
    add("Role", el("span", { text: r.role.role + (r.role.confidence ? " (" + r.role.confidence + " confidence)" : "") + (r.role.reason ? ": " + r.role.reason : "") }));
    sum.append(kv);
    const sig = (r.role.signals || []);
    if (sig.length) {
      sum.append(el("ul", { class: "signals", "aria-label": "Role signals" }, sig.map((s) =>
        el("li", { class: s.available ? "" : "off" }, el("span", { text: (s.available ? "● " : "○ ") + s.detail }), el("span", { class: "pt", text: s.kind.replace(/_/g, " ") + (s.points_to !== "none" ? " → " + s.points_to : "") })))));
    }
    dBody.append(sum);

    // connections
    const conn = el("section");
    conn.append(el("h3", { text: "Reads " + r.reads + " · read by " + r.readBy }));
    const up = P.upstream[key] || [], down = P.downstream[key] || [];
    if (up.length) conn.append(el("p", { class: "small faint", style: "margin:4px 0", text: "Reads" }), el("div", { class: "linklist" }, up.map(tableButton)));
    if (down.length) conn.append(el("p", { class: "small faint", style: "margin:10px 0 4px", text: "Read by" }), el("div", { class: "linklist" }, down.map(tableButton)));
    if (!up.length && !down.length) conn.append(el("p", { class: "empty", text: "Declared but not read by any model." }));
    dBody.append(conn);

    // unknowns
    const unk = (r.d.unknown || []).filter((u) => !/value statistics/.test(u.what));
    if (unk.length) {
      dBody.append(el("section", {}, el("h3", { text: "What KumoSQL could not tell" }),
        el("ul", { class: "unk" }, unk.map((u) => el("li", {}, el("b", { text: u.what + ": " }), u.reason)))));
    }

    // columns
    const colSec = el("section");
    colSec.append(el("h3", { text: r.cols.length + " columns" }));
    const meanings = describeMeanings(r);
    const attrs = Object.fromEntries(((r.prof && r.prof.attributes) || []).map((a) => [a.column, a]));
    const tbl = el("table", { class: "cols" }, el("thead", {}, el("tr", {}, el("th", { text: "Column" }), el("th", { text: "Description and meaning" }))));
    const tb = el("tbody");
    for (const c of r.cols) {
      const doc = r.docs[c] && r.docs[c].description;
      const a = attrs[c];
      let mean = meanings[c];
      if (mean && /\.\.\.$/.test(mean) && a && a.meaning) mean = a.meaning;
      if (!mean && a && a.meaning) mean = a.meaning;
      const cell = el("td");
      cell.append(doc ? el("div", { text: doc }) : el("div", { class: "faint", text: "No description" }));
      if (mean) cell.append(el("code", { class: "mean", text: TK.meaning(mean) }));
      else if (a && a.status === "unknown") cell.append(el("div", { class: "rel", style: "color:var(--t-unk)", text: "Meaning unknown: " + (REASON_TEXT[a.reason] || a.reason || "") }));
      else if (r.isSrc) cell.append(el("div", { class: "rel", text: "Source column (declared; no meaning to trace)" }));
      if (a && a.transform) cell.append(el("div", { class: "tr" }, el("i", { style: "background:" + Ku.transformColor(a.transform) }), a.transform));
      tb.append(el("tr", {}, el("td", { class: "cn", text: c }), cell));
    }
    tbl.append(tb);
    colSec.append(r.cols.length ? tbl : el("p", { class: "empty", text: "No columns are listed." }));
    dBody.append(colSec);

    drawer.hidden = false;
    requestAnimationFrame(() => { drawer.classList.add("open"); backdrop.classList.add("open"); });
    dBody.scrollTop = 0;
    document.getElementById("d-close").focus({ preventScroll: true });
    if (!fromHash) { try { history.replaceState(null, "", "#t=" + encodeURIComponent(r.short)); } catch (e) { /* file: */ } }
  }
  function close() {
    drawer.classList.remove("open");
    backdrop.classList.remove("open");
    setTimeout(() => { if (!drawer.classList.contains("open")) drawer.hidden = true; }, 200);
    try { history.replaceState(null, "", location.pathname + location.search); } catch (e) { /* file: */ }
    if (lastFocus && lastFocus.focus) lastFocus.focus();
  }
  document.getElementById("d-close").addEventListener("click", close);
  backdrop.addEventListener("click", close);
  document.addEventListener("keydown", (e) => {
    if (!drawer.classList.contains("open")) return;
    if (e.key === "Escape") close();
    if (e.key === "Tab") {
      const f = [...drawer.querySelectorAll("button, [href], [tabindex]:not([tabindex='-1'])")].filter((x) => x.offsetParent !== null);
      if (!f.length) return;
      if (e.shiftKey && document.activeElement === f[0]) { e.preventDefault(); f[f.length - 1].focus(); }
      else if (!e.shiftKey && document.activeElement === f[f.length - 1]) { e.preventDefault(); f[0].focus(); }
    }
  });

  qEl.addEventListener("input", update);
  sortEl.addEventListener("change", update);
  buildFacets();
  update();
  const m = /#t=([^&]+)/.exec(location.hash);
  if (m) { const s = decodeURIComponent(m[1]); const r = recs.find((x) => x.short === s); if (r) open(r.key, true); }
})();
