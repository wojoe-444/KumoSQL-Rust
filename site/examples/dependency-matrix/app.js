/* Example 03 · Dependency matrix: N×N models and sources, cells = consumed column counts. */
(function () {
  "use strict";
  const P = Kumo.project;
  const LN = Kumo.data.lineage || { explain: [], consumed_columns: {}, model_filters: {} };
  const el = Kumo.el, svg = Kumo.svg;

  const models = Object.keys(P.models), sources = Object.keys(P.sources);
  const ups = (k) => P.upstream[k] || [];
  const readers = {};
  for (const m of models) for (const u of ups(m)) (readers[u] = readers[u] || []).push(m);
  const unread = sources.filter((s) => !(readers[s] || []).length);
  const topoIdx = {};
  (P.topological_order || []).forEach((k, i) => { topoIdx[k] = i; });
  const declared = (t) => (P.models[t] ? P.models[t].output_columns : (P.sources[t] && P.sources[t].columns) || []);

  // consumed columns per (row, col), deduplicated
  const cons = {};
  let phantomTotal = 0;
  for (const [m, cols] of Object.entries(LN.consumed_columns || {})) {
    for (const c of cols) {
      const k = m + "\u0000" + c.table;
      const e = (cons[k] = cons[k] || { cols: [], set: new Set(), phantom: 0 });
      if (e.set.has(c.column)) continue;
      e.set.add(c.column);
      const ph = !declared(c.table).includes(c.column);
      if (ph) { e.phantom++; phantomTotal++; }
      e.cols.push({ column: c.column, phantom: ph });
    }
  }
  document.getElementById("n-phantom").textContent = phantomTotal;

  // which output columns use a consumed column; which filters touch it
  const uses = {}, conds = {};
  for (const e of LN.explain) for (const s of e.lineage.sources || []) {
    const k = e.column.table + "\u0000" + s.table + "." + s.column;
    (uses[k] = uses[k] || []).push(e.column.column);
  }
  for (const [m, f] of Object.entries(LN.model_filters || {})) for (const r of f.rows || []) for (const c of r.columns || []) {
    const k = m + "\u0000" + c.table + "." + c.column;
    (conds[k] = conds[k] || []).push(r.kind + ": " + r.condition);
  }

  // reachability with hop counts (BFS upward)
  const reach = {};
  for (const m of models) {
    const dist = new Map(), q = [[m, 0]];
    while (q.length) {
      const [n, d] = q.shift();
      for (const u of ups(n)) if (!dist.has(u)) { dist.set(u, { d: d + 1, via: n }); q.push([u, d + 1]); }
    }
    reach[m] = dist;
  }
  function pathTo(m, t) {
    const out = [t];
    let cur = t;
    while (cur !== m) { const r = reach[m].get(cur); if (!r) return null; cur = r.via; out.push(cur); }
    return out; // t ... m
  }

  // dataset order: topological over the dataset graph, ties by Kumo.datasets()
  const base = Kumo.datasets();
  const dsUp = {};
  for (const m of models) for (const u of ups(m)) {
    const a = Kumo.dataset(u), b = Kumo.dataset(m);
    if (a !== b) (dsUp[b] = dsUp[b] || new Set()).add(a);
  }
  function dsOrder(present) {
    const left = base.filter((d) => present.has(d)), out = [];
    while (left.length) {
      const i = left.findIndex((d) => ![...(dsUp[d] || [])].some((a) => left.includes(a)));
      out.push(left.splice(i < 0 ? 0 : i, 1)[0]);
    }
    return out;
  }

  // ---------- state ----------
  const state = { trans: false, unread: false, pin: null, cur: null };
  const C = 15, GL = 124, RL = 196, TOPL = 196;
  const host = document.getElementById("matrix");
  let nodes = [], idx = {}, groups = [], root, X0, Y0, N;
  let bandR, bandC, cursorEl, pinEl, rowLabs = [], colLabs = [];

  const bin = (v) => (v >= 10 ? 3 : v >= 6 ? 2 : v >= 3 ? 1 : 0);
  const OP = [0.16, 0.34, 0.58, 0.86];
  const cellAt = (r, c) => {
    const row = nodes[r], col = nodes[c];
    const direct = cons[row + "\u0000" + col];
    const ind = !direct && P.models[row] && reach[row].get(col);
    return { row, col, direct, ind };
  };

  function build() {
    const list = models.concat(sources.filter((s) => state.unread || !unread.includes(s)));
    const present = new Set(list.map(Kumo.dataset));
    const order = dsOrder(present);
    nodes = []; groups = [];
    for (const d of order) {
      const mem = list.filter((k) => Kumo.dataset(k) === d).sort((a, b) => {
        const sa = Kumo.isSource(a), sb = Kumo.isSource(b);
        if (sa && sb) return Kumo.table(a).localeCompare(Kumo.table(b));
        return Kumo.layer(a) - Kumo.layer(b) || (topoIdx[a] ?? 0) - (topoIdx[b] ?? 0);
      });
      groups.push({ ds: d, start: nodes.length, n: mem.length, src: mem.every(Kumo.isSource) });
      nodes.push(...mem);
    }
    idx = {}; nodes.forEach((k, i) => { idx[k] = i; });
    N = nodes.length;
    X0 = GL + RL; Y0 = TOPL;
    const W = X0 + N * C + 96, H = Y0 + N * C + 40;
    host.textContent = "";
    root = svg("svg", { width: W, height: H, viewBox: `0 0 ${W} ${H}`, tabindex: 0, role: "application", "aria-roledescription": "matrix", "aria-label": `Dependency matrix, ${N} by ${N}. Use arrow keys to move, Enter to pin.` });
    // group shading and separators
    groups.forEach((g, gi) => {
      if (gi % 2 === 1) {
        root.append(svg("rect", { class: "gshade", x: X0, y: Y0 + g.start * C, width: N * C, height: g.n * C }));
        root.append(svg("rect", { class: "gshade", x: X0 + g.start * C, y: Y0, width: g.n * C, height: N * C }));
      }
    });
    bandR = svg("rect", { class: "band", x: 0, y: 0, width: 0, height: C, visibility: "hidden" });
    bandC = svg("rect", { class: "band", x: 0, y: 0, width: C, height: 0, visibility: "hidden" });
    root.append(bandR, bandC);
    root.append(svg("line", { class: "diag", x1: X0, y1: Y0, x2: X0 + N * C, y2: Y0 + N * C }));
    for (const g of groups) {
      const y = Y0 + g.start * C, x = X0 + g.start * C;
      if (g.start) {
        root.append(svg("line", { class: "gsep", x1: GL - 10, y1: y, x2: X0 + N * C, y2: y }));
        root.append(svg("line", { class: "gsep", x1: x, y1: TOPL - 8, x2: x, y2: Y0 + N * C }));
      }
      root.append(svg("rect", { x: GL - 10, y: y + 1, width: 4, height: g.n * C - 2, rx: 1.5, style: `fill:${Kumo.datasetColor(g.ds)}` }));
      root.append(svg("rect", { x: x + 1, y: Y0 - 8, width: g.n * C - 2, height: 4, rx: 1.5, style: `fill:${Kumo.datasetColor(g.ds)}` }));
      const t = svg("text", { class: "glab" + (g.src ? " src" : ""), x: 0, y: y + 11, text: g.ds });
      root.append(t);
      if (g.src && g.n >= 2) root.append(svg("text", { class: "glab src", x: 0, y: y + 24, text: "source", style: "font-size:10px" }));
    }
    rowLabs = []; colLabs = [];
    nodes.forEach((k, i) => {
      const s = Kumo.isSource(k) ? " src" : "";
      const rl = svg("text", { class: "rlab" + s, x: X0 - 6, y: Y0 + i * C + 11, "text-anchor": "end", text: Kumo.table(k) });
      const cx = X0 + i * C + C / 2 + 4;
      const cl = svg("text", { class: "clab" + s, x: cx, y: Y0 - 12, transform: `rotate(-90 ${cx} ${Y0 - 12})`, text: Kumo.table(k) });
      root.append(rl, cl);
      rowLabs.push(rl); colLabs.push(cl);
    });
    // cells
    const cellG = svg("g", {});
    root.append(cellG);
    for (let r = 0; r < N; r++) for (let c = 0; c < N; c++) {
      const { direct, ind } = cellAt(r, c);
      const x = X0 + c * C, y = Y0 + r * C;
      if (direct) {
        const v = direct.cols.length, b = bin(v);
        const g = svg("g", { class: "cell" });
        g.append(svg("rect", { x, y, width: C, height: C, rx: 2, style: `fill:var(--ink);fill-opacity:${OP[b]}` }));
        g.append(svg("text", { x: x + C / 2, y: y + 11, "text-anchor": "middle", style: `fill:${b >= 2 ? "var(--panel)" : "var(--ink)"}`, text: String(v) }));
        if (direct.phantom) g.append(svg("path", { class: "tick", d: `M${x + C - 5},${y} L${x + C},${y} L${x + C},${y + 5} Z` }));
        cellG.append(g);
      } else if (ind && state.trans) {
        const rr = ind.d === 2 ? 3.4 : ind.d === 3 ? 2.6 : 2;
        cellG.append(svg("circle", { class: "tdot", cx: x + C / 2, cy: y + C / 2, r: rr }));
      }
    }
    // margins
    const mx = X0 + N * C + 10;
    root.append(svg("text", { class: "marghead", x: mx, y: Y0 - 12, text: state.trans ? "reads · all" : "reads" }));
    nodes.forEach((k, i) => {
      if (!P.models[k]) return;
      const direct = ups(k).filter((u) => k + "\u0000" + u in cons && idx[u] != null);
      const cols = direct.reduce((a, u) => a + cons[k + "\u0000" + u].cols.length, 0);
      root.append(svg("text", { class: "marg", x: mx, y: Y0 + i * C + 11, text: state.trans ? `${direct.length} · ${[...reach[k].keys()].filter((u) => idx[u] != null).length}` : `${direct.length} · ${cols} col` }));
    });
    root.append(svg("text", { class: "marghead", x: X0 - 6, y: Y0 + N * C + 18, "text-anchor": "end", text: "read by" }));
    nodes.forEach((k, i) => {
      const n = (readers[k] || []).length;
      if (n) root.append(svg("text", { class: "marg", x: X0 + i * C + C / 2, y: Y0 + N * C + 18, "text-anchor": "middle", text: String(n) }));
    });
    cursorEl = svg("rect", { class: "cursor", width: C, height: C, rx: 2, visibility: "hidden" });
    pinEl = svg("rect", { class: "pin", width: C + 2, height: C + 2, rx: 3, visibility: "hidden" });
    root.append(pinEl, cursorEl);
    const hit = svg("rect", { x: X0, y: Y0, width: N * C, height: N * C, style: "fill:transparent;cursor:crosshair" });
    root.append(hit);
    host.append(root);

    hit.addEventListener("mousemove", (ev) => {
      const pt = toLocal(ev);
      const c = Math.floor((pt.x - X0) / C), r = Math.floor((pt.y - Y0) / C);
      if (r < 0 || c < 0 || r >= N || c >= N) return;
      focusCell(r, c, ev);
    });
    hit.addEventListener("mouseleave", () => { clearFocus(); });
    hit.addEventListener("click", (ev) => {
      const pt = toLocal(ev);
      const c = Math.floor((pt.x - X0) / C), r = Math.floor((pt.y - Y0) / C);
      if (r >= 0 && c >= 0 && r < N && c < N) pin(r, c);
    });
    root.addEventListener("keydown", (ev) => {
      let cur = state.cur || (state.pin ? [idx[state.pin[0]], idx[state.pin[1]]] : [0, 0]);
      let [r, c] = cur;
      const moves = { ArrowUp: [-1, 0], ArrowDown: [1, 0], ArrowLeft: [0, -1], ArrowRight: [0, 1] };
      if (moves[ev.key]) {
        ev.preventDefault();
        r = Math.min(N - 1, Math.max(0, r + moves[ev.key][0]));
        c = Math.min(N - 1, Math.max(0, c + moves[ev.key][1]));
        focusCell(r, c, null);
      } else if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); pin(r, c); }
      else if (ev.key === "Escape") { clearFocus(); }
    });
    root.addEventListener("focus", () => {
      const p = state.pin ? [idx[state.pin[0]], idx[state.pin[1]]] : [0, 0];
      if (p[0] != null && p[1] != null) focusCell(p[0], p[1], null);
    });
    root.addEventListener("blur", () => clearFocus());
    drawPin();
  }
  function toLocal(ev) {
    const r = root.getBoundingClientRect();
    return { x: ev.clientX - r.left, y: ev.clientY - r.top };
  }

  // ---------- focus / tooltip ----------
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function place(x, y) {
    const r = tip.getBoundingClientRect();
    if (x + r.width > innerWidth - 8) x = Math.max(8, x - r.width - 28);
    if (y + r.height > innerHeight - 8) y = Math.max(8, innerHeight - r.height - 8);
    tip.style.left = x + "px"; tip.style.top = y + "px";
  }
  let lastOn = [];
  function focusCell(r, c, ev) {
    state.cur = [r, c];
    bandR.setAttribute("x", GL - 10); bandR.setAttribute("y", Y0 + r * C); bandR.setAttribute("width", X0 - GL + 10 + N * C); bandR.setAttribute("visibility", "visible");
    bandC.setAttribute("x", X0 + c * C); bandC.setAttribute("y", TOPL - 8); bandC.setAttribute("height", N * C + 8); bandC.setAttribute("visibility", "visible");
    cursorEl.setAttribute("x", X0 + c * C); cursorEl.setAttribute("y", Y0 + r * C); cursorEl.setAttribute("visibility", "visible");
    for (const l of lastOn) l.classList.remove("on");
    lastOn = [rowLabs[r], colLabs[c]];
    for (const l of lastOn) l.classList.add("on");
    const { row, col, direct, ind } = cellAt(r, c);
    let html = `<div class="t-h">${Kumo.esc(Kumo.short(row))}</div><div class="t-s">reads from</div><div class="t-h">${Kumo.esc(Kumo.short(col))}</div>`;
    if (direct) {
      html += `<div class="t-s">${direct.cols.length} column${direct.cols.length === 1 ? "" : "s"} read directly${direct.phantom ? ` · ${direct.phantom} not in declared columns` : ""}</div>`;
      html += `<div class="t-c">${direct.cols.slice(0, 10).map((x) => Kumo.esc(x.column) + (x.phantom ? "*" : "")).join(", ")}${direct.cols.length > 10 ? ", …" : ""}</div>`;
    } else if (ind) html += `<div class="t-s">Indirect: ${ind.d} hops, via ${Kumo.esc(Kumo.short(ind.via))}</div>`;
    else if (r === c) html = `<div class="t-h">${Kumo.esc(Kumo.short(row))}</div><div class="t-s">diagonal</div>`;
    else html += `<div class="t-s">${Kumo.isSource(row) ? "Sources read nothing." : "No dependency."}</div>`;
    tip.innerHTML = html; tip.hidden = false;
    if (ev) place(ev.clientX + 14, ev.clientY + 14);
    else { const b = cursorEl.getBoundingClientRect(); place(b.right + 10, b.bottom + 6); }
    document.getElementById("status").textContent = `${Kumo.short(row)} ← ${Kumo.short(col)}: ${direct ? direct.cols.length + " columns" : ind ? "indirect, " + ind.d + " hops" : "none"}`;
  }
  function clearFocus() {
    tip.hidden = true;
    if (!bandR) return;
    bandR.setAttribute("visibility", "hidden"); bandC.setAttribute("visibility", "hidden"); cursorEl.setAttribute("visibility", "hidden");
    for (const l of lastOn) l.classList.remove("on");
    lastOn = [];
  }
  function pin(r, c) { state.pin = [nodes[r], nodes[c]]; drawPin(); renderDetail(); }
  function drawPin() {
    if (!state.pin || idx[state.pin[0]] == null || idx[state.pin[1]] == null) { pinEl.setAttribute("visibility", "hidden"); return; }
    pinEl.setAttribute("x", X0 + idx[state.pin[1]] * C - 1); pinEl.setAttribute("y", Y0 + idx[state.pin[0]] * C - 1); pinEl.setAttribute("visibility", "visible");
  }

  // ---------- detail ----------
  const detail = document.getElementById("detail");
  function renderDetail() {
    detail.textContent = "";
    if (!state.pin) { detail.append(el("p", { class: "label", text: "Pinned cell" }), el("h2", { text: "Nothing pinned" })); return; }
    const [row, col] = state.pin;
    const direct = cons[row + "\u0000" + col];
    const ind = !direct && P.models[row] && reach[row].get(col);
    detail.append(el("p", { class: "label", text: "Pinned cell" }));
    detail.append(el("h2", { class: "mono" }, Kumo.short(row), el("span", { class: "faint", text: "  ←  " }), Kumo.short(col)));
    if (direct) {
      detail.append(el("p", { class: "sub", text: `${Kumo.short(row)} reads ${direct.cols.length} column${direct.cols.length === 1 ? "" : "s"} of ${Kumo.short(col)}. For each one: the output columns computed from it, or the condition that reads it.` }));
      const tb = el("tbody", {});
      for (const x of direct.cols) {
        const key = row + "\u0000" + col + "." + x.column;
        const u = uses[key] || [], cd = conds[key] || [];
        tb.append(el("tr", {},
          el("td", { class: "mono" }, x.column, x.phantom ? el("span", { class: "flag", text: "not a declared column", title: `Not in ${Kumo.short(col)}'s declared columns` }) : null),
          el("td", {}, u.length ? el("div", { class: "uses" }, [...new Set(u)].map((c) => el("code", { text: c }))) : el("span", { class: "faint", text: "none" })),
          el("td", { class: "cond" }, cd.length ? [...new Set(cd)].map((c) => el("div", { text: c })) : u.length ? "" : el("span", { class: "faint", text: "no output column or row filter lists it" }))));
      }
      detail.append(el("table", { class: "data" }, el("thead", {}, el("tr", {}, el("th", { text: "Column read" }), el("th", { text: `Feeds output columns of ${Kumo.table(row)}` }), el("th", { text: "Row filter or join" }))), tb));
    } else if (ind) {
      const p = pathTo(row, col);
      detail.append(el("p", { class: "sub", text: `No direct read. ${Kumo.short(row)} depends on ${Kumo.short(col)} through ${ind.d - 1} intermediate model${ind.d === 2 ? "" : "s"} (shortest path):` }));
      detail.append(el("div", { class: "path" }, p.flatMap((k, i) => [i ? el("span", { class: "arr", text: "→" }) : null, el("span", { class: "chip" }, el("span", { class: "dot", style: `background:${Kumo.datasetColor(k)}` }), Kumo.short(k))])));
    } else {
      detail.append(el("p", { class: "sub", text: Kumo.isSource(row) ? `${Kumo.short(row)} is a source; it reads nothing in the project.` : `${Kumo.short(row)} does not depend on ${Kumo.short(col)}, directly or indirectly.` }));
    }
  }

  // ---------- controls ----------
  const tBtn = document.getElementById("trans"), uBtn = document.getElementById("unread");
  tBtn.addEventListener("click", () => { state.trans = !state.trans; tBtn.setAttribute("aria-pressed", String(state.trans)); build(); });
  uBtn.textContent = `Include unread sources (${unread.length})`;
  uBtn.addEventListener("click", () => { state.unread = !state.unread; uBtn.setAttribute("aria-pressed", String(state.unread)); build(); });

  const keys = document.getElementById("keys");
  const ramp = el("span", { class: "ramp" }, ["1–2", "3–5", "6–9", "10+"].map((t, i) => el("span", { class: "sw", style: `background:color-mix(in srgb, var(--ink) ${Math.round(OP[i] * 100)}%, var(--panel));color:${i >= 2 ? "var(--panel)" : "var(--ink)"}`, text: t })));
  const dotKey = () => { const s = svg("svg", { width: 44, height: 12, "aria-hidden": "true" }); [3.4, 2.6, 2].forEach((r, i) => s.append(svg("circle", { cx: 6 + i * 15, cy: 6, r, style: "fill:var(--ink-3)" }))); return s; };
  const tickKey = () => { const s = svg("svg", { width: 14, height: 14, "aria-hidden": "true" }); s.append(svg("rect", { x: 0, y: 0, width: 14, height: 14, rx: 2, style: "fill:var(--ink);fill-opacity:.16" }), svg("path", { d: "M9,0 L14,0 L14,5 Z", style: "fill:var(--s-changes)" })); return s; };
  keys.append(el("span", {}, "Columns read ", ramp), el("span", {}, dotKey(), " indirect: 2, 3, 4+ hops"), el("span", {}, tickKey(), " names a column the table does not declare"));

  build();
  pin(idx["monorail-sample.executive_reporting_company_dev.department_scorecard"], idx["monorail-sample.finance_reporting_company_dev.budget_variance"]);
})();
