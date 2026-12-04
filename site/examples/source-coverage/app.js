/* Example 10: source column coverage. Reverse index of traces.pipeline ultimate sources, plus
 * impact.columns condition_only entries, over every declared source column. */
(function () {
  "use strict";
  const K = window.KUMO, P = K.project, TR = K.traces, IM = K.impact, L = K.lineage;
  const { el, svg, esc, short } = Kumo;
  const STATUS = {
    read: { label: "Feeds model columns", color: "var(--c-read)" },
    cond: { label: "Conditions only", color: "var(--c-cond)" },
    none: { label: "Read by nothing", color: "var(--c-none)" },
  };

  // ---- index -------------------------------------------------------------------------------
  const readers = new Map(); // "table.col" -> [{table, column}]
  for (const [ck, tr] of Object.entries(TR.pipeline)) {
    const model = tr.hops[0] && tr.hops[0].model;
    const column = model && ck.startsWith(model + ".") ? ck.slice(model.length + 1) : ck.slice(ck.lastIndexOf(".") + 1);
    for (const s of tr.sources || []) {
      const k = s.node + "." + s.column;
      if (!readers.has(k)) readers.set(k, []);
      readers.get(k).push({ table: model, column });
    }
  }
  const unknownModels = new Set(L.explain.filter((e) => e.lineage.status === "unknown").map((e) => e.column.table));

  const cols = [];
  for (const [t, s] of Object.entries(P.sources)) {
    for (const c of s.columns || []) {
      const k = t + "." + c;
      const rd = readers.get(k) || [];
      const imp = IM.columns[k];
      const condBy = new Map(); // model -> reasons
      if (imp) for (const kind of ["drop_column", "change_expression"]) {
        const ci = imp[kind];
        if (!ci) continue;
        for (const a of ci.affected || []) if (a.via === "condition_only") {
          if (!condBy.has(a.model)) condBy.set(a.model, new Set());
          for (const r of a.reasons || []) condBy.get(a.model).add(r);
        }
      }
      const status = rd.length ? "read" : imp ? "cond" : "none";
      const doc = ((P.column_docs[t] || {})[c] || {}).description || ((s.columns_doc || {})[c] || {}).description;
      cols.push({
        key: k, table: t, column: c, readers: rd, readerTables: new Set(rd.map((r) => r.table)), condBy, status, doc,
        suspect: status === "cond" && [...condBy.keys()].some((m) => unknownModels.has(m)),
      });
    }
  }
  const byTable = new Map();
  for (const c of cols) { if (!byTable.has(c.table)) byTable.set(c.table, []); byTable.get(c.table).push(c); }
  const counts = { read: 0, cond: 0, none: 0 };
  for (const c of cols) counts[c.status]++;
  const deadTables = [...byTable.entries()].filter(([, cs]) => cs.every((c) => c.status === "none")).map(([t]) => t);
  const maxReach = Math.max(...cols.map((c) => c.readers.length));

  // ---- tiles -------------------------------------------------------------------------------
  const tile = (n, kText, color, p) => el("div", { class: "tile" }, el("b", { text: String(n) }),
    el("div", { class: "k" }, color ? el("i", { style: "background:" + color }) : null, kText), p ? el("p", {}, p) : null);
  document.getElementById("tiles").append(
    tile(cols.length, "declared source columns", null, "On " + byTable.size + " source tables."),
    tile(counts.read, STATUS.read.label, STATUS.read.color, Math.round((100 * counts.read) / cols.length) + "% end up in at least one model column."),
    tile(counts.cond, STATUS.cond.label, STATUS.cond.color, "Used to join, filter or group rows, never as a value. " + cols.filter((c) => c.suspect).length + " of these may feed an unresolved column."),
    tile(counts.none, STATUS.none.label, STATUS.none.color, deadTables.length + " source tables are read by nothing at all."));

  // ---- tooltip -----------------------------------------------------------------------------
  const tip = el("div", { class: "tooltip", hidden: true });
  document.body.append(tip);
  function showTip(html, x, y) {
    tip.innerHTML = html; tip.hidden = false;
    const r = tip.getBoundingClientRect();
    let left = x + 12, top = y + 12;
    if (left + r.width > window.innerWidth - 8) left = Math.max(8, x - r.width - 12);
    if (top + r.height > window.innerHeight - 8) top = Math.max(8, y - r.height - 12);
    tip.style.left = left + "px"; tip.style.top = top + "px";
  }
  const hideTip = () => { tip.hidden = true; };

  // ---- matrix ------------------------------------------------------------------------------
  const OUT_DS = ["cta_analytics", "executive_reporting", "finance_reporting", "ops_reporting", "org_reporting"];
  const outputs = Object.keys(P.models).filter((m) => OUT_DS.includes(Kumo.dataset(m)) && P.models[m].kind !== "assertion")
    .sort((a, b) => OUT_DS.indexOf(Kumo.dataset(a)) - OUT_DS.indexOf(Kumo.dataset(b)) || short(a).localeCompare(short(b)));
  const tables = [...byTable.keys()].sort((a, b) => {
    const sa = byTable.get(a), sb = byTable.get(b);
    const ra = sa.filter((c) => c.status !== "none").length / sa.length, rb = sb.filter((c) => c.status !== "none").length / sb.length;
    return Kumo.datasets().indexOf(Kumo.dataset(a)) - Kumo.datasets().indexOf(Kumo.dataset(b)) || rb - ra || short(a).localeCompare(short(b));
  });
  // cell data: source table x output model -> {read: Set(source cols), outCols: Set, cond: Set}
  const cell = (t, m) => {
    const read = new Map(), cond = [];
    for (const c of byTable.get(t)) {
      const outCols = c.readers.filter((r) => r.table === m).map((r) => r.column);
      if (outCols.length) read.set(c.column, outCols);
      else if (c.condBy.has(m)) cond.push(c.column);
    }
    return { read, cond };
  };
  const cells = new Map();
  for (const t of tables) for (const m of outputs) cells.set(t + "|" + m, cell(t, m));
  const maxCell = Math.max(1, ...[...cells.values()].map((v) => v.read.size));

  const state = { filter: "cond", q: "", sort: "table", table: null };
  const mx = document.getElementById("matrix");
  function renderMatrix() {
    const LABW = 236, COVW = 130, CW = 32, RH = 22, HEADH = 196, PAD = 8;
    const X0 = LABW + COVW + 16;
    const W = X0 + outputs.length * CW + 50;
    const H = HEADH + tables.length * RH + PAD;
    mx.replaceChildren();
    mx.setAttribute("width", W); mx.setAttribute("height", H); mx.setAttribute("viewBox", "0 0 " + W + " " + H);
    // dataset bands for output columns
    let i0 = 0;
    for (const ds of OUT_DS) {
      const n = outputs.filter((m) => Kumo.dataset(m) === ds).length;
      if (!n) continue;
      if (OUT_DS.indexOf(ds) % 2 === 0) mx.append(svg("rect", { class: "band", x: X0 + i0 * CW, y: HEADH - 8, width: n * CW, height: H - HEADH + 8 }));
      mx.append(svg("rect", { x: X0 + i0 * CW + 2, y: HEADH - 6, width: n * CW - 4, height: 3, rx: 1.5, fill: Kumo.datasetColor(ds) }));
      i0 += n;
    }
    outputs.forEach((m, i) => {
      const x = X0 + i * CW + CW / 2;
      const t = svg("text", { class: "ch", transform: "translate(" + (x + 3) + "," + (HEADH - 14) + ") rotate(-55)", text: short(m) });
      mx.append(t);
    });
    mx.append(svg("text", { class: "cnt", x: LABW + 4, y: HEADH - 14, text: "declared columns" }));
    tables.forEach((t, r) => {
      const y = HEADH + r * RH;
      const cs = byTable.get(t);
      const dead = cs.every((c) => c.status === "none");
      const g = svg("g", { class: "row" + (state.table === t ? " on" : ""), tabindex: 0, role: "button", "aria-label": short(t) + ": list its columns" });
      g.append(svg("rect", { class: "rowbg", x: 0, y, width: LABW + COVW + 8, height: RH, rx: 3 }));
      g.append(svg("circle", { cx: 8, cy: y + RH / 2, r: 4, fill: Kumo.datasetColor(t) }));
      const name = short(t);
      g.append(svg("text", { class: "rl" + (dead ? " dead" : ""), x: 18, y: y + RH / 2 + 4, text: name.length > 31 ? name.slice(0, 30) + "…" : name }));
      // coverage bar
      let x = LABW;
      const segW = COVW - 30;
      for (const st of ["read", "cond", "none"]) {
        const n = cs.filter((c) => c.status === st).length;
        if (!n) continue;
        const w = Math.max(2, (n / cs.length) * segW - 1);
        g.append(svg("rect", { x, y: y + 7, width: w, height: 8, rx: 1, fill: STATUS[st].color, opacity: st === "none" ? 0.55 : 1 }));
        x += w + 1;
      }
      g.append(svg("text", { class: "cnt", x: LABW + segW + 6, y: y + RH / 2 + 4, text: String(cs.length) }));
      const html = "<b>" + esc(short(t)) + "</b><br>" + ["read", "cond", "none"].map((st) => cs.filter((c) => c.status === st).length + " " + STATUS[st].label.toLowerCase()).join("<br>");
      g.addEventListener("mousemove", (ev) => showTip(html, ev.clientX, ev.clientY));
      g.addEventListener("mouseleave", hideTip);
      const pick = () => { state.table = state.table === t ? null : t; hideTip(); renderMatrix(); renderList(); if (state.table) document.getElementById("list-panel").scrollIntoView({ behavior: "smooth", block: "start" }); };
      g.addEventListener("click", pick);
      g.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); pick(); } });
      mx.append(g);
      mx.append(svg("line", { class: "g", x1: X0, x2: X0 + outputs.length * CW, y1: y + RH, y2: y + RH }));
      outputs.forEach((m, i) => {
        const v = cells.get(t + "|" + m);
        const cx = X0 + i * CW + CW / 2, cy = y + RH / 2;
        if (v.read.size) mx.append(svg("circle", { class: "dot", cx, cy, r: 2.6 + 5.4 * Math.sqrt(v.read.size / maxCell) }));
        else if (v.cond.length) mx.append(svg("circle", { class: "ring", cx, cy, r: 4 }));
        else return;
        const hit = svg("rect", { class: "hit", x: cx - CW / 2, y, width: CW, height: RH });
        const h = "<b>" + esc(short(t)) + "</b> → <b>" + esc(short(m)) + "</b>" +
          (v.read.size ? "<div>" + v.read.size + " source column" + (v.read.size === 1 ? "" : "s") + " feed output columns:</div><ul>" +
            [...v.read.entries()].slice(0, 8).map(([c, outs]) => "<li><code>" + esc(c) + "</code> → " + outs.slice(0, 4).map((o) => "<code>" + esc(o) + "</code>").join(", ") + (outs.length > 4 ? " +" + (outs.length - 4) : "") + "</li>").join("") +
            (v.read.size > 8 ? "<li>and " + (v.read.size - 8) + " more</li>" : "") + "</ul>" : "") +
          (v.cond.length ? "<div>Only in conditions: " + v.cond.map((c) => "<code>" + esc(c) + "</code>").join(", ") + "</div>" : "");
        hit.addEventListener("mousemove", (ev) => showTip(h, ev.clientX, ev.clientY));
        hit.addEventListener("mouseleave", hideTip);
        mx.append(hit);
      });
    });
  }
  document.getElementById("legend").append(
    el("span", {}, el("i", { style: "background:" + STATUS.read.color }), STATUS.read.label),
    el("span", {}, el("i", { style: "background:" + STATUS.cond.color }), STATUS.cond.label),
    el("span", {}, el("i", { style: "background:" + STATUS.none.color + ";opacity:.55" }), STATUS.none.label),
    el("span", {}, (() => { const s = svg("svg", { width: 18, height: 14 }); s.append(svg("circle", { cx: 9, cy: 7, r: 5, fill: "var(--c-read)" })); return s; })(), "source columns feed output columns"),
    el("span", {}, (() => { const s = svg("svg", { width: 18, height: 14 }); s.append(svg("circle", { cx: 9, cy: 7, r: 4, fill: "none", stroke: "var(--c-cond)", "stroke-width": 1.6 })); return s; })(), "reaches only through conditions"));

  // ---- list --------------------------------------------------------------------------------
  const filtersEl = document.getElementById("filters");
  const FILTERS = [["all", "All", cols.length, null], ["read", STATUS.read.label, counts.read, STATUS.read.color], ["cond", STATUS.cond.label, counts.cond, STATUS.cond.color], ["none", STATUS.none.label, counts.none, STATUS.none.color]];
  function renderFilters() {
    filtersEl.replaceChildren(...FILTERS.map(([v, lab, n, color]) => {
      const b = el("button", { class: "btn", type: "button", "aria-pressed": String(state.filter === v) }, color ? el("i", { style: "background:" + color }) : null, lab + " ", el("span", { class: "faint" }, String(n)));
      b.addEventListener("click", () => { state.filter = v; renderFilters(); renderList(); });
      return b;
    }));
  }
  const pill = (st) => el("span", { class: "pill" }, el("i", { style: "background:" + STATUS[st].color }), STATUS[st].label);

  function colRow(c) {
    const d = el("details", { class: "col" });
    let usage;
    if (c.status === "read") {
      usage = c.readers.length + " model column" + (c.readers.length === 1 ? "" : "s") + " in " + c.readerTables.size + " model" + (c.readerTables.size === 1 ? "" : "s");
      if (c.condBy.size) usage += ", plus conditions in " + c.condBy.size;
    } else if (c.status === "cond") {
      usage = "Conditions in " + [...c.condBy.keys()].map((m) => Kumo.table(m)).join(", ");
    } else usage = c.doc ? c.doc : "No model reads it";
    const sum = el("summary", {},
      pill(c.status),
      el("span", { class: "cname" }, el("span", { class: "chev", "aria-hidden": "true" }, "›"), c.column),
      el("span", { class: "usage" + (c.status === "none" ? " faint" : "") }, usage, c.suspect ? el("span", { style: "color:var(--c-cond)" }, " · may feed an unresolved column") : null),
      el("span", { class: "reach", title: "Reach: model columns built from it" }, c.readers.length ? el("span", { class: "rb", style: "width:" + Math.max(3, (28 * c.readers.length) / maxReach) + "px" }) : null, String(c.readers.length)));
    d.append(sum);
    d.addEventListener("toggle", () => {
      if (!d.open || d.querySelector(".body")) return;
      const body = el("div", { class: "body" });
      if (c.doc && c.status !== "none") body.append(el("p", { class: "faint", style: "margin-bottom:6px" }, c.doc));
      if (c.readers.length) {
        const byM = new Map();
        for (const r of c.readers) { if (!byM.has(r.table)) byM.set(r.table, []); byM.get(r.table).push(r.column); }
        const ul = el("ul", {});
        for (const [m, cs] of [...byM.entries()].sort((a, b) => Kumo.layer(a[0]) - Kumo.layer(b[0]) || short(a[0]).localeCompare(short(b[0])))) {
          ul.append(el("li", {}, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(m) + ";margin-right:6px" }), short(m) + ": ", ...cs.sort().map((x, i) => [i ? ", " : "", el("code", { text: x })])));
        }
        body.append(el("div", {}, "Built into:"), ul);
      }
      if (c.condBy.size) {
        const ul = el("ul", {});
        for (const [m, rs] of c.condBy) ul.append(el("li", {}, short(m) + (rs.size ? ": " : ""), el("span", { class: "faint" }, [...rs].slice(0, 2).join("; ").replace(/monorail-sample./g, "").replace(/_company_dev/g, ""))));
        body.append(el("div", { style: c.readers.length ? "margin-top:8px" : "" }, "Used in row conditions by:"), ul);
      }
      if (c.suspect) body.append(el("div", { class: "note" }, "Heuristic: a model conditioned by this column also has a column KumoSQL could not resolve (", el("code", { text: "status: unknown" }), "). In the SQL this column may well feed that value. See the transform mix example."));
      if (c.status === "none") body.append(el("p", {}, "No trace ends at this column, and ", el("code", { text: "impact.columns" }), " has no entry for it. Dropping it from the source would not affect any model in this project."));
      d.append(body);
    });
    return d;
  }

  const listEl = document.getElementById("list");
  const tblflt = document.getElementById("tblflt");
  function renderList() {
    const q = state.q.trim().toLowerCase();
    let shown = cols.filter((c) => (state.filter === "all" || c.status === state.filter) && (!state.table || c.table === state.table) &&
      (!q || c.column.toLowerCase().includes(q) || short(c.table).toLowerCase().includes(q)));
    tblflt.replaceChildren();
    if (state.table) {
      const b = el("button", { class: "btn", type: "button" }, "Show all tables");
      b.addEventListener("click", () => { state.table = null; renderMatrix(); renderList(); });
      tblflt.append("Table: ", el("code", { text: short(state.table) }), b);
    }
    if (!shown.length) { listEl.replaceChildren(el("p", { class: "empty" }, "No source columns match.")); return; }
    if (state.sort === "reach") {
      shown = shown.slice().sort((a, b) => b.readers.length - a.readers.length || b.condBy.size - a.condBy.size || a.key.localeCompare(b.key));
      const grp = el("div", { class: "grp" });
      for (const c of shown) {
        const r = colRow(c);
        r.querySelector(".cname").append(el("span", { class: "faint", style: "font-family:var(--font-body);font-size:12px" }, "  " + short(c.table)));
        grp.append(r);
      }
      listEl.replaceChildren(grp);
      return;
    }
    const groups = [];
    for (const t of tables) {
      const cs = shown.filter((c) => c.table === t);
      if (!cs.length) continue;
      const all = byTable.get(t);
      const cov = el("span", { class: "cov", "aria-hidden": "true" }, ...["read", "cond", "none"].map((st) => {
        const n = all.filter((c) => c.status === st).length;
        return n ? el("span", { style: "width:" + (100 * n / all.length) + "%;background:" + STATUS[st].color + (st === "none" ? ";opacity:.55" : "") }) : null;
      }));
      const order = { read: 0, cond: 1, none: 2 };
      cs.sort((a, b) => order[a.status] - order[b.status] || b.readers.length - a.readers.length || a.column.localeCompare(b.column));
      groups.push(el("div", { class: "grp" },
        el("h3", {}, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(t) }), el("span", { class: "mono" }, short(t)), cov,
          el("span", { class: "meta" }, ["read", "cond", "none"].map((st) => all.filter((c) => c.status === st).length).join(" · ") + " of " + all.length)),
        ...cs.map(colRow)));
    }
    listEl.replaceChildren(...groups);
  }
  document.getElementById("q").addEventListener("input", (e) => { state.q = e.target.value; renderList(); });
  document.getElementById("sort").addEventListener("change", (e) => { state.sort = e.target.value; renderList(); });

  renderMatrix();
  renderFilters();
  renderList();
})();
