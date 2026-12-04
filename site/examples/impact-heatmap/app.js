/* Example 12 · Impact heatmap. Data: KUMO.project, KUMO.impact. No network requests. */
(function () {
  "use strict";
  const P = Kumo.project;
  const I = Kumo.data.impact;
  const el = Kumo.el, svg = Kumo.svg;

  const SEV_LABEL = {
    breaks: "Breaks", breaks_indirectly: "Breaks indirectly",
    changes_values: "Changes values", may_change_behavior: "May change behavior",
  };
  const SEV_RANK = { breaks: 4, breaks_indirectly: 3, changes_values: 2, may_change_behavior: 1 };
  const MODE_SEVS = { columns: ["breaks", "breaks_indirectly"], table: ["breaks", "breaks_indirectly"], expr: ["changes_values", "may_change_behavior"] };
  const shortText = (s) => String(s).replace(/monorail-sample\.([A-Za-z0-9_]+?)(?:_company_dev)?\./g, "$1.");
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");
  const worse = (a, b) => (!a ? b : !b ? a : SEV_RANK[b] > SEV_RANK[a] ? b : a);
  const state = { mode: "columns", open: new Set(["monorail-sample.cta_gtfs.routes"]), showZero: false, cur: { r: 0, c: 0 }, agreeText: null };

  // ---- models across the top, grouped by dataset in topological order -------
  const topo = (P.topological_order || []).filter((k) => P.models[k]);
  for (const k of Object.keys(P.models)) if (!topo.includes(k)) topo.push(k);
  const modelDs = Kumo.datasets().filter((d) => topo.some((k) => Kumo.dataset(k) === d));
  const models = [];
  for (const d of modelDs) for (const k of topo) if (Kumo.dataset(k) === d) models.push(k);

  // ---- per-source cells ---------------------------------------------------
  const sources = Object.keys(P.sources);
  const colsOf = {};
  for (const ck of Object.keys(I.columns)) {
    const tk = ck.split(".").slice(0, 3).join(".");
    if (P.sources[tk]) (colsOf[tk] = colsOf[tk] || []).push(ck.slice(tk.length + 1));
  }
  const kindFor = (mode) => (mode === "expr" ? "change_expression" : "drop_column");

  // cell = { sev, items: [{column?, severity, reasons, via, distance}] }
  function columnCells(src, col, kind) {
    const rec = I.columns[src + "." + col];
    const ci = rec && rec[kind];
    const cells = {};
    if (!ci) return cells;
    for (const a of ci.affected) cells[a.model] = { sev: a.severity, items: [{ column: col, severity: a.severity, reasons: a.reasons, via: a.via, distance: a.distance }] };
    return cells;
  }
  function sourceCells(src, mode) {
    const cells = {};
    if (mode === "table") {
      for (const a of I.tables[src].affected) cells[a.model] = { sev: a.severity, items: [{ severity: a.severity, reasons: a.reasons, via: a.via, distance: a.distance }] };
      return cells;
    }
    for (const col of colsOf[src] || []) {
      const cc = columnCells(src, col, kindFor(mode));
      for (const [m, c] of Object.entries(cc)) {
        const cur = (cells[m] = cells[m] || { sev: null, items: [] });
        cur.sev = worse(cur.sev, c.sev);
        cur.items.push(c.items[0]);
      }
    }
    for (const c of Object.values(cells)) c.items.sort((x, y) => SEV_RANK[y.severity] - SEV_RANK[x.severity] || x.column.localeCompare(y.column));
    return cells;
  }

  // Do the two drop views agree? Computed, not assumed.
  (function agreement() {
    let total = 0, same = 0;
    for (const s of sources) {
      const a = sourceCells(s, "columns"), b = sourceCells(s, "table");
      for (const m of new Set([...Object.keys(a), ...Object.keys(b)])) { total++; if (a[m] && b[m] && a[m].sev === b[m].sev) same++; }
    }
    const li = document.getElementById("agree");
    li.textContent = total === same
      ? `In this project the two drop views agree in all ${total} non-empty cells: every model that reads a source reads at least one of its declared columns, and the severities match. They would differ for a model that reads a table without naming a column KumoSQL can attribute (for example SELECT COUNT(*)).`
      : `The two drop views differ in ${total - same} of ${total} non-empty cells, where a model reads the table without a column KumoSQL attributes.`;
    state.agreeText = total === same ? "same" : total - same;
  })();

  // ---- controls -----------------------------------------------------------

  const modeBtns = [...document.querySelectorAll("#mode button")];
  modeBtns.forEach((b) => b.addEventListener("click", () => { state.mode = b.dataset.mode; render(); }));
  document.getElementById("showZero").addEventListener("change", (e) => { state.showZero = e.target.checked; render(); });
  document.getElementById("expandAll").addEventListener("click", () => { sources.forEach((s) => (colsOf[s] || []).length && state.open.add(s)); render(); });
  document.getElementById("collapseAll").addEventListener("click", () => { state.open.clear(); render(); });

  // dataset key
  const dsrow = document.getElementById("dsrow");
  for (const d of modelDs) dsrow.append(el("span", {}, el("i", { style: "background:" + Kumo.datasetColor(d) }), d));

  // ---- geometry -----------------------------------------------------------
  const LABEL_W = 268, CELL = 22, GAP = 3, PITCH = CELL + GAP, GROUP_GAP = 10, HEAD = 196, ROW = 27, REACH_W = 110;
  const colX = {};
  {
    let x = LABEL_W, prev = null;
    for (const m of models) {
      const d = Kumo.dataset(m);
      if (prev !== null && d !== prev) x += GROUP_GAP;
      colX[m] = x;
      x += PITCH;
      prev = d;
    }
    var GRID_RIGHT = x;
  }
  const W = GRID_RIGHT + 14 + REACH_W;

  // ---- render -------------------------------------------------------------
  const grid = document.getElementById("grid");
  const tip = document.getElementById("tip");
  let rows = [];

  function buildRows() {
    const out = [];
    const list = sources.map((s) => ({ s, cells: sourceCells(s, state.mode) }));
    list.forEach((r) => (r.reach = Object.keys(r.cells).length));
    list.sort((a, b) => b.reach - a.reach || Kumo.short(a.s).localeCompare(Kumo.short(b.s)));
    for (const r of list) {
      if (!r.reach && !state.showZero) continue;
      out.push({ type: "source", key: r.s, cells: r.cells, reach: r.reach });
      if (state.open.has(r.s)) {
        const kind = kindFor(state.mode);
        const cols = (colsOf[r.s] || []).map((c) => ({ c, cells: columnCells(r.s, c, kind) }));
        cols.forEach((x) => (x.reach = Object.keys(x.cells).length));
        cols.sort((a, b) => b.reach - a.reach || a.c.localeCompare(b.c));
        for (const x of cols) out.push({ type: "column", key: r.s, column: x.c, cells: x.cells, reach: x.reach });
      }
    }
    return out;
  }

  function cellMark(sev, x, y, s) {
    const c = Kumo.severityColor(sev);
    if (sev === "breaks" || sev === "changes_values") return svg("rect", { x, y, width: s, height: s, rx: 3, fill: c });
    if (sev === "breaks_indirectly") return svg("rect", { x: x + 0.75, y: y + 0.75, width: s - 1.5, height: s - 1.5, rx: 3, fill: "url(#hatch)", stroke: c, "stroke-width": 1.5 });
    return svg("rect", { x: x + 1.5, y: y + 1.5, width: s - 3, height: s - 3, rx: 3, fill: "var(--panel)", stroke: c, "stroke-width": 2 });
  }

  function render() {
    modeBtns.forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.mode === state.mode)));
    renderInfo();
    rows = buildRows();
    state.cur.r = Math.min(state.cur.r, rows.length - 1);

    const H = HEAD + rows.length * ROW + 8;
    grid.textContent = "";
    grid.setAttribute("width", W);
    grid.setAttribute("height", H);
    grid.setAttribute("viewBox", `0 0 ${W} ${H}`);

    const defs = svg("defs", {}, svg("pattern", { id: "hatch", width: 5, height: 5, patternUnits: "userSpaceOnUse", patternTransform: "rotate(45)" },
      svg("rect", { width: 5, height: 5, fill: "var(--panel)" }),
      svg("line", { x1: 0, y1: 0, x2: 0, y2: 5, stroke: Kumo.severityColor("breaks_indirectly"), "stroke-width": 2.6 })));
    grid.append(defs);

    // headers
    grid.append(svg("text", { class: "head", x: 0, y: HEAD - 10, text: "Source · sorted by reach" }));
    grid.append(svg("text", { class: "head", x: GRID_RIGHT + 14, y: HEAD - 10, text: "Reach" }));
    const crossCol = svg("rect", { class: "crossh", x: 0, y: HEAD - 4, width: PITCH, height: rows.length * ROW + 4, visibility: "hidden" });
    grid.append(crossCol);
    const mLabels = {};
    for (const m of models) {
      const x = colX[m] + CELL / 2;
      grid.append(svg("rect", { x: colX[m] - 1, y: HEAD - 7, width: PITCH - 1, height: 4, rx: 1.5, fill: Kumo.datasetColor(m) }));
      const t = svg("text", { class: "mlabel", x: 0, y: 0, transform: `translate(${x + 4},${HEAD - 14}) rotate(-58)`, text: Kumo.table(m) });
      t.append(svg("title", { text: Kumo.short(m) }));
      mLabels[m] = t;
      grid.append(t);
    }

    const maxReach = Math.max(1, ...rows.map((r) => r.reach));
    const body = svg("g", {});
    grid.append(body);
    rows.forEach((r, i) => {
      const y = HEAD + i * ROW;
      const g = svg("g", {});
      const bg = svg("rect", { class: "rowbg" + (r.type === "column" ? " sub" : ""), x: 0, y: y - 1, width: W, height: ROW, rx: 4 });
      g.append(bg);
      r.bg = bg;
      if (r.type === "source") {
        const hasCols = (colsOf[r.key] || []).length > 0;
        const lab = svg("g", { class: hasCols ? "toggle" : "" });
        if (hasCols) {
          const open = state.open.has(r.key);
          lab.append(svg("path", { class: "tri", d: open ? `M2 ${y + 9}l8 0l-4 6z` : `M3 ${y + 7}l6 4l-6 4z` }));
          lab.addEventListener("click", () => { toggle(r.key); });
        }
        const nm = svg("text", { class: "rlabel", x: 16, y: y + 16 });
        nm.append(svg("tspan", { class: "rds", text: Kumo.dataset(r.key) + "." }), svg("tspan", { text: Kumo.table(r.key) }));
        lab.append(nm);
        g.append(lab);
      } else {
        const t = svg("text", { class: "rlabel col", x: 30, y: y + 16, text: r.column });
        g.append(t);
      }
      for (const m of models) {
        const x = colX[m], cy = y + (ROW - CELL) / 2 - 1;
        const c = r.cells[m];
        if (c) g.append(cellMark(c.sev, x, cy, CELL));
        else g.append(svg("rect", { class: "empty", x: x + CELL / 2 - 2, y: cy + CELL / 2 - 2, width: 4, height: 4, rx: 2 }));
      }
      const bw = (r.reach / maxReach) * (REACH_W - 34);
      g.append(svg("rect", { class: "reachbar", x: GRID_RIGHT + 14, y: y + 8, width: Math.max(bw, r.reach ? 2 : 0), height: 8, rx: 2 }));
      g.append(svg("text", { class: "reach", x: GRID_RIGHT + 14 + bw + 6, y: y + 16, text: r.reach }));
      body.append(g);
    });

    const cursor = svg("rect", { class: "cursor", width: CELL + 4, height: CELL + 4, rx: 4, visibility: "hidden" });
    grid.append(cursor);
    grid._cursor = cursor;
    grid._cross = crossCol;
    grid._labels = mLabels;
  }

  function renderInfo() {
    const info = document.getElementById("modeinfo");
    const txt = {
      columns: ["Drop its columns: ", "each cell is the worst severity among that source's read columns if each is dropped (", "drop_column", ")."],
      table: ["Drop the table: ", "each cell is the severity if the whole source table is dropped (", "drop_table", ")."],
      expr: ["Change its columns: ", "each cell is the worst severity if the expression behind a column changes (", "change_expression", "). A changed value flows on; a filter or join column may change which rows appear."],
    }[state.mode];
    info.textContent = "";
    info.append(el("b", { text: txt[0] }), txt[1], el("code", { text: txt[2] }), txt[3]);
    if (state.mode !== "expr" && state.agreeText === "same") info.append(" In this project the two drop views match cell for cell; see the note below.");
    const leg = document.getElementById("legend");
    leg.textContent = "";
    for (const s of MODE_SEVS[state.mode]) {
      leg.append(el("span", {}, svg("svg", { width: 18, height: 18, viewBox: "0 0 18 18", "aria-hidden": "true" },
        svg("defs", {}, svg("pattern", { id: "hatchL" + s, width: 5, height: 5, patternUnits: "userSpaceOnUse", patternTransform: "rotate(45)" },
          svg("rect", { width: 5, height: 5, fill: "var(--panel)" }), svg("line", { x1: 0, y1: 0, x2: 0, y2: 5, stroke: Kumo.severityColor("breaks_indirectly"), "stroke-width": 2.6 }))),
        legendMark(s)), SEV_LABEL[s]));
    }
    leg.append(el("span", {}, svg("svg", { width: 18, height: 18, viewBox: "0 0 18 18", "aria-hidden": "true" }, svg("rect", { class: "", x: 7, y: 7, width: 4, height: 4, rx: 2, fill: "var(--rule)" })), "not reached"));
    leg.append(el("span", { class: "sep" }));
    leg.append(el("span", { class: "faint", text: "Dataset bars above the model names match the key on the grid." }));
  }
  function legendMark(s) {
    const c = Kumo.severityColor(s);
    if (s === "breaks_indirectly") return svg("rect", { x: 1.75, y: 1.75, width: 14.5, height: 14.5, rx: 3, fill: "url(#hatchL" + s + ")", stroke: c, "stroke-width": 1.5 });
    if (s === "may_change_behavior") return svg("rect", { x: 2.5, y: 2.5, width: 13, height: 13, rx: 3, fill: "var(--panel)", stroke: c, "stroke-width": 2 });
    return svg("rect", { x: 1, y: 1, width: 16, height: 16, rx: 3, fill: c });
  }

  function toggle(key) {
    if (state.open.has(key)) state.open.delete(key); else state.open.add(key);
    const idx = rows.findIndex((r) => r.type === "source" && r.key === key);
    render();
    if (idx >= 0) state.cur.r = rows.findIndex((r) => r.type === "source" && r.key === key);
  }

  // ---- hover / keyboard ---------------------------------------------------
  function hitTest(evt) {
    const pt = grid.getBoundingClientRect();
    const sx = W / pt.width;
    const x = (evt.clientX - pt.left) * sx, y = (evt.clientY - pt.top) * sx;
    const r = Math.floor((y - HEAD) / ROW);
    if (r < 0 || r >= rows.length) return null;
    const c = models.findIndex((m) => x >= colX[m] - 1 && x < colX[m] + PITCH);
    return { r, c, inLabel: x < LABEL_W - 4 };
  }

  function show(r, c, anchor) {
    const row = rows[r];
    rows.forEach((x) => x.bg && x.bg.classList.remove("hot"));
    Object.values(grid._labels).forEach((t) => t.classList.remove("hot"));
    if (!row) return hide();
    row.bg.classList.add("hot");
    if (c < 0) { grid._cursor.setAttribute("visibility", "hidden"); grid._cross.setAttribute("visibility", "hidden"); tip.hidden = true; return; }
    const m = models[c];
    grid._labels[m].classList.add("hot");
    grid._cross.setAttribute("x", colX[m] - 1.5);
    grid._cross.setAttribute("visibility", "visible");
    const y = HEAD + r * ROW + (ROW - CELL) / 2 - 1;
    grid._cursor.setAttribute("x", colX[m] - 2);
    grid._cursor.setAttribute("y", y - 2);
    grid._cursor.setAttribute("visibility", "visible");

    const cell = row.cells[m];
    tip.textContent = "";
    const subject = row.type === "column" ? Kumo.short(row.key) + "." + row.column : Kumo.short(row.key);
    const verb = state.mode === "expr" ? "Change " : "Drop ";
    tip.append(el("h4", { text: Kumo.short(m) }));
    tip.append(el("div", { class: "tsub", text: verb + (row.type === "source" && state.mode === "table" ? "table " : row.type === "source" ? "columns of " : "") + subject }));
    if (!cell) {
      tip.append(el("div", { class: "r", text: "Not reached by this change." }));
    } else {
      const ul = el("ul", {});
      const max = 6;
      cell.items.slice(0, max).forEach((it) => {
        const head = el("div", {});
        if (it.column) head.append(el("code", { text: it.column }), " ");
        head.append(el("span", { text: SEV_LABEL[it.severity] + " · " + plural(it.distance, "step") }));
        const g = svg("svg", { width: 14, height: 14, viewBox: "0 0 14 14", "aria-hidden": "true" }, legendSmall(it.severity));
        ul.append(el("li", {}, g, el("div", {}, head, el("div", { class: "r", text: it.reasons.map(shortText).join("; ") }))));
      });
      tip.append(ul);
      if (cell.items.length > max) tip.append(el("div", { class: "more", text: "+ " + plural(cell.items.length - max, "more column") }));
    }
    tip.hidden = false;
    placeTip(anchor);
  }
  function legendSmall(s) {
    const c = Kumo.severityColor(s);
    if (s === "breaks_indirectly") return svg("g", {}, svg("rect", { x: 2, y: 2, width: 10, height: 10, rx: 2, fill: "var(--panel)", stroke: c, "stroke-width": 1.5 }), svg("line", { x1: 4, y1: 10, x2: 10, y2: 4, stroke: c, "stroke-width": 2 }));
    if (s === "may_change_behavior") return svg("rect", { x: 2.5, y: 2.5, width: 9, height: 9, rx: 2, fill: "var(--panel)", stroke: c, "stroke-width": 2 });
    return svg("rect", { x: 1.5, y: 1.5, width: 11, height: 11, rx: 2, fill: c });
  }
  function placeTip(anchor) {
    const tw = tip.offsetWidth, th = tip.offsetHeight;
    let x = anchor.x + 16, y = anchor.y + 16;
    if (x + tw > window.innerWidth - 8) x = Math.max(8, anchor.x - tw - 16);
    if (y + th > window.innerHeight - 8) y = Math.max(8, anchor.y - th - 16);
    tip.style.left = x + "px";
    tip.style.top = y + "px";
  }
  function hide() {
    tip.hidden = true;
    if (grid._cursor) { grid._cursor.setAttribute("visibility", "hidden"); grid._cross.setAttribute("visibility", "hidden"); }
    rows.forEach((x) => x.bg && x.bg.classList.remove("hot"));
    if (grid._labels) Object.values(grid._labels).forEach((t) => t.classList.remove("hot"));
  }

  grid.addEventListener("mousemove", (e) => {
    const h = hitTest(e);
    if (!h) return hide();
    show(h.r, h.c, { x: e.clientX, y: e.clientY });
  });
  grid.addEventListener("mouseleave", hide);

  function anchorFor(r, c) {
    const b = grid.getBoundingClientRect();
    const s = b.width / W;
    const m = models[Math.max(c, 0)];
    return { x: b.left + (colX[m] + CELL) * s, y: b.top + (HEAD + r * ROW + CELL) * s };
  }
  grid.addEventListener("focus", () => { show(state.cur.r, state.cur.c, anchorFor(state.cur.r, state.cur.c)); });
  grid.addEventListener("blur", hide);
  grid.addEventListener("keydown", (e) => {
    const cur = state.cur;
    let used = true;
    if (e.key === "ArrowRight") cur.c = Math.min(models.length - 1, cur.c + 1);
    else if (e.key === "ArrowLeft") cur.c = Math.max(0, cur.c - 1);
    else if (e.key === "ArrowDown") cur.r = Math.min(rows.length - 1, cur.r + 1);
    else if (e.key === "ArrowUp") cur.r = Math.max(0, cur.r - 1);
    else if (e.key === "Home") cur.c = 0;
    else if (e.key === "End") cur.c = models.length - 1;
    else if (e.key === "Enter" || e.key === " ") {
      const row = rows[cur.r];
      if (row) toggle(row.key);
    } else if (e.key === "Escape") { hide(); used = true; }
    else used = false;
    if (!used) return;
    e.preventDefault();
    show(cur.r, cur.c, anchorFor(cur.r, cur.c));
  });
  window.addEventListener("scroll", () => { if (document.activeElement !== grid) hide(); }, { passive: true });

  render();
})();
