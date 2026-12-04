/* Example 11 · Blast radius. Data: KUMO.project, KUMO.impact. No network requests. */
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
  const SEV_ORDER = ["breaks", "breaks_indirectly", "changes_values", "may_change_behavior"];
  const VIA = {
    output_column: "reads it into an output column",
    condition_only: "uses it only in a filter, join, grouping or ordering",
    model_dependency: "reads an affected model",
  };
  const KIND_VERB = { drop_table: "Dropping", drop_column: "Dropping", change_expression: "Changing the expression of" };

  // Severity mark: color plus shape, so severity never rests on color alone.
  function mark(sev, r) {
    const c = Kumo.severityColor(sev);
    if (sev === "breaks") return svg("circle", { r, fill: c });
    if (sev === "changes_values") {
      const d = r * 1.25;
      return svg("path", { d: `M0 ${-d}L${d} 0L0 ${d}L${-d} 0Z`, fill: c });
    }
    if (sev === "breaks_indirectly") {
      return svg("g", {}, svg("circle", { r: r - 1, fill: "var(--panel)", stroke: c, "stroke-width": 2 }),
        svg("circle", { r: r * 0.38, fill: c }));
    }
    return svg("circle", { r: r - 1, fill: "var(--panel)", stroke: c, "stroke-width": 2 });
  }
  function glyph(sev, size) {
    size = size || 14;
    return svg("svg", { class: "glyph", width: size, height: size, viewBox: "-7 -7 14 14", "aria-hidden": "true" }, mark(sev, 5));
  }
  const shortText = (s) => String(s).replace(/monorail-sample\.([A-Za-z0-9_]+?)(?:_company_dev)?\./g, "$1.");
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");

  // ---- target index -------------------------------------------------------
  const colsByTable = {};
  for (const ck of Object.keys(I.columns)) {
    const tk = ck.split(".").slice(0, 3).join(".");
    (colsByTable[tk] = colsByTable[tk] || []).push(ck.slice(tk.length + 1));
  }
  const reach = (ci) => (ci ? ci.affected.length : 0);
  for (const tk of Object.keys(colsByTable)) {
    colsByTable[tk].sort((a, b) => reach(I.columns[tk + "." + b].drop_column) - reach(I.columns[tk + "." + a].drop_column) || a.localeCompare(b));
  }

  const state = { table: "monorail-sample.cta_gtfs.routes", column: "route_id", kind: "drop_column", focus: null };
  readHash();

  // ---- controls -----------------------------------------------------------
  const pickTable = document.getElementById("pickTable");
  const pickColumn = document.getElementById("pickColumn");
  const kindBtns = [...document.querySelectorAll("#pickKind button")];

  const byDs = {};
  for (const tk of Object.keys(I.tables)) (byDs[Kumo.dataset(tk)] = byDs[Kumo.dataset(tk)] || []).push(tk);
  for (const ds of Kumo.datasets()) {
    if (!byDs[ds]) continue;
    const src = byDs[ds].some(Kumo.isSource);
    const g = el("optgroup", { label: ds + (src ? " (source)" : " (models)") });
    byDs[ds].sort((a, b) => Kumo.table(a).localeCompare(Kumo.table(b)));
    for (const tk of byDs[ds]) {
      const n = reach(I.tables[tk]);
      g.append(el("option", { value: tk, text: Kumo.short(tk) + (n ? "  ·  " + plural(n, "model") : "  ·  no readers") }));
    }
    pickTable.append(g);
  }
  pickTable.addEventListener("change", () => {
    state.table = pickTable.value;
    const cols = colsByTable[state.table] || [];
    if (state.kind !== "drop_table" && cols.length) state.column = cols[0];
    else { state.column = ""; state.kind = "drop_table"; }
    state.focus = null;
    render();
  });
  pickColumn.addEventListener("change", () => {
    state.column = pickColumn.value;
    if (!state.column) state.kind = "drop_table";
    else if (state.kind === "drop_table") state.kind = "drop_column";
    state.focus = null;
    render();
  });
  kindBtns.forEach((b) => b.addEventListener("click", () => {
    if (b.disabled) return;
    state.kind = b.dataset.kind;
    if (state.kind === "drop_table") state.column = "";
    else if (!state.column) state.column = (colsByTable[state.table] || [])[0] || "";
    state.focus = null;
    render();
  }));

  const PRESETS = [
    ["monorail-sample.cta_gtfs.routes", "route_id", "drop_column", "Drop routes.route_id"],
    ["monorail-sample.org.job_roles", "hourly_rate_usd", "change_expression", "Change job_roles.hourly_rate_usd"],
    ["monorail-sample.finance.supplier_invoices", "amount_usd", "drop_column", "Drop supplier_invoices.amount_usd"],
    ["monorail-sample.cta_staging_company_dev.dim_rail_station", "station_id", "change_expression", "Change dim_rail_station.station_id"],
    ["monorail-sample.org.departments", "", "drop_table", "Drop org.departments"],
    ["monorail-sample.ops_reporting_company_dev.incident_summary", "", "drop_table", "Drop a terminal model"],
  ];
  const presetBox = document.getElementById("presets");
  for (const [t, c, k, label] of PRESETS) {
    if (!I.tables[t] || (c && !I.columns[t + "." + c])) continue;
    presetBox.append(el("button", { type: "button", class: "chip", text: label, onclick: () => {
      Object.assign(state, { table: t, column: c, kind: k, focus: null }); render();
    } }));
  }

  // ---- render -------------------------------------------------------------
  function current() {
    if (state.kind === "drop_table") return I.tables[state.table];
    const rec = I.columns[state.table + "." + state.column];
    return rec && rec[state.kind];
  }

  function render() {
    if (!I.tables[state.table]) state.table = "monorail-sample.cta_gtfs.routes";
    const cols = colsByTable[state.table] || [];
    if (state.column && !cols.includes(state.column)) state.column = "";
    if (!state.column) state.kind = "drop_table";

    pickTable.value = state.table;
    pickColumn.textContent = "";
    pickColumn.append(el("option", { value: "", text: "(whole table)" }));
    for (const c of cols) {
      const n = reach(I.columns[state.table + "." + c].drop_column);
      pickColumn.append(el("option", { value: c, text: c + "  ·  " + plural(n, "model") }));
    }
    pickColumn.disabled = !cols.length;
    pickColumn.value = state.column;
    for (const b of kindBtns) {
      const k = b.dataset.kind;
      b.setAttribute("aria-pressed", String(k === state.kind));
      b.disabled = k !== "drop_table" && !cols.length;
    }
    writeHash();

    const ci = current();
    if (!ci) return;
    renderSummary(ci);
    renderTree(ci);
    renderList(ci);
  }

  function targetLabel() {
    return state.kind === "drop_table" ? Kumo.short(state.table) : Kumo.short(state.table) + "." + state.column;
  }

  function renderSummary(ci) {
    const A = ci.affected;
    const n = {};
    for (const a of A) n[a.severity] = (n[a.severity] || 0) + 1;
    const maxD = A.reduce((m, a) => Math.max(m, a.distance), 0);
    const what = el("code", { text: targetLabel() });
    const h = document.getElementById("summary");
    h.textContent = "";
    const verb = KIND_VERB[state.kind] + " " + (state.kind === "drop_table" ? (Kumo.isSource(state.table) ? "source " : "model ") : "column ");
    if (!A.length) {
      h.append(verb, what, " reaches no model in the project.");
    } else {
      const bits = [];
      if (n.breaks) bits.push("breaks " + plural(n.breaks, "model") + " directly");
      if (n.breaks_indirectly) bits.push(plural(n.breaks_indirectly, "more model") + " break downstream of those");
      if (n.changes_values) bits.push("changes values in " + plural(n.changes_values, "model"));
      if (n.may_change_behavior) bits.push("may change rows in " + plural(n.may_change_behavior, "model"));
      const joined = bits.length > 1 ? bits.slice(0, -1).join(", ") + " and " + bits[bits.length - 1] : bits[0];
      h.append(verb, what, " " + joined + ", reaching " + plural(maxD, "step") + " downstream.");
    }

    const counts = document.getElementById("counts");
    counts.textContent = "";
    counts.append(el("div", { class: "count" }, el("div", { class: "n", text: A.length }), el("div", { class: "l", text: "affected models" })));
    counts.append(el("div", { class: "count" }, el("div", { class: "n", text: maxD }), el("div", { class: "l", text: "max distance" })));
    for (const s of SEV_ORDER) {
      if (!n[s]) continue;
      counts.append(el("div", { class: "count" }, el("div", { class: "n" }, glyph(s, 14), String(n[s])), el("div", { class: "l", text: SEV_LABEL[s].toLowerCase() })));
    }

    const note = document.getElementById("safety");
    note.textContent = "";
    const body = el("div", {});
    body.append(el("b", { text: "safe_to_delete: " + ci.safe_to_delete + ". " }), ci.safe_to_delete_note);
    if (!ci.complete && ci.incomplete_reasons.length) {
      body.append(el("br"), el("b", { text: "Incomplete: " }), ci.incomplete_reasons.map((r) => r.replace(/_/g, " ")).join("; ") + ".");
    }
    if (ci.unknown && ci.unknown.length) body.append(el("br"), el("b", { text: "Unknown readers: " }), String(ci.unknown.length));
    note.append(body);
  }

  // ---- tree ---------------------------------------------------------------
  const COL_W = 252, ROW_H = 46, PAD_X = 26, TOP = 40, R = 8;

  function renderTree(ci) {
    const root = state.table;
    const A = ci.affected;
    const tree = document.getElementById("tree");
    tree.textContent = "";
    tree.classList.remove("focus");
    const legend = document.getElementById("legend");
    legend.textContent = "";

    const kids = {};
    const byModel = {};
    for (const a of A) {
      byModel[a.model] = a;
      const parent = a.path.length >= 2 ? a.path[a.path.length - 2] : root;
      (kids[parent] = kids[parent] || []).push(a.model);
    }
    const order = (x, y) => SEV_RANK[byModel[y].severity] - SEV_RANK[byModel[x].severity] || Kumo.table(x).localeCompare(Kumo.table(y));
    for (const k of Object.keys(kids)) kids[k].sort(order);

    const pos = {};
    let row = 0;
    (function place(k, depth) {
      const ch = kids[k] || [];
      ch.forEach((c) => place(c, depth + 1));
      const y = ch.length ? (pos[ch[0]].y + pos[ch[ch.length - 1]].y) / 2 : TOP + 22 + row++ * ROW_H;
      pos[k] = { x: PAD_X + depth * COL_W, y };
    })(root, 0);
    if (!A.length) pos[root].y = TOP + 22;

    const maxD = A.reduce((m, a) => Math.max(m, a.distance), 0);
    const W = PAD_X + maxD * COL_W + 240;
    const H = Math.max(TOP + 22 + Math.max(row, 1) * ROW_H, 120);
    tree.setAttribute("width", W);
    tree.setAttribute("height", H);
    tree.setAttribute("viewBox", `0 0 ${W} ${H}`);

    for (let d = 0; d <= maxD; d++) {
      const x = PAD_X + d * COL_W;
      if (d % 2 === 1) tree.append(svg("rect", { class: "band", x: x - 30, y: 0, width: COL_W, height: H, rx: 6 }));
      tree.append(svg("text", { class: "colhead", x: x - R, y: 18, text: d === 0 ? "Changed" : plural(d, "step") + " away" }));
    }

    const edgeEls = {};
    const edges = svg("g", {});
    tree.append(edges);
    for (const a of A) {
      const p = pos[a.path.length >= 2 ? a.path[a.path.length - 2] : root], c = pos[a.model];
      const x1 = p.x + R + 2, x2 = c.x - R - 2, mx = (x1 + x2) / 2;
      const e = svg("path", { class: "edge", d: `M${x1} ${p.y}C${mx} ${p.y} ${mx} ${c.y} ${x2} ${c.y}` });
      edgeEls[a.model] = e;
      edges.append(e);
    }

    const nodeEls = {};
    const nodes = svg("g", {});
    tree.append(nodes);
    const label = (g, key, x, y) => {
      let name = Kumo.table(key);
      if (name.length > 31) name = name.slice(0, 30) + "…";
      g.append(svg("text", { class: "tds", x, y: y - 3, text: Kumo.dataset(key) }));
      g.append(svg("text", { class: "tname", x, y: y + 12, text: name }));
    };

    // root
    const rg = svg("g", {});
    const rp = pos[root];
    rg.append(svg("rect", { x: rp.x - R, y: rp.y - R, width: 2 * R, height: 2 * R, rx: 3, fill: "var(--ink)" }));
    rg.append(svg("text", { class: "tds", x: rp.x + R + 7, y: rp.y - 3, text: Kumo.dataset(root) }));
    rg.append(svg("text", { class: "tname", x: rp.x + R + 7, y: rp.y + 12, text: Kumo.table(root) + (state.column ? "." + state.column : "") }));
    nodes.append(rg);

    for (const a of A) {
      const p = pos[a.model];
      const g = svg("g", {
        class: "node", tabindex: "0", role: "button",
        "aria-label": `${Kumo.short(a.model)}: ${SEV_LABEL[a.severity]}, ${plural(a.distance, "step")} away`,
        transform: `translate(${p.x},${p.y})`,
      });
      g.append(svg("circle", { class: "halo", r: R + 4 }));
      g.append(mark(a.severity, R));
      g.append(svg("title", { text: `${Kumo.short(a.model)}\n${SEV_LABEL[a.severity]} · ${plural(a.distance, "step")} away\n${a.reasons.map(shortText).join("\n")}` }));
      label(g, a.model, R + 7, 0);
      g.addEventListener("mouseenter", () => highlight(a.model, false));
      g.addEventListener("mouseleave", () => highlight(state.focus, false));
      g.addEventListener("click", () => select(a.model, true));
      g.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(a.model, true); } });
      nodeEls[a.model] = g;
      nodes.append(g);
    }

    tree._edges = edgeEls;
    tree._nodes = nodeEls;
    tree._by = byModel;

    if (!A.length) {
      const msg = ci.terminal
        ? "Nothing in the project reads this model. It is a terminal output: dashboards or queries outside the project may still read it."
        : "Nothing in the project reads this " + (state.kind === "drop_table" ? "table." : "column.");
      legend.append(el("div", { class: "empty", style: "width:100%" }, el("b", { text: "No affected models" }), msg));
      return;
    }
    const present = SEV_ORDER.filter((s) => A.some((a) => a.severity === s));
    legend.append(el("span", {}, svg("svg", { class: "glyph", width: 14, height: 14, viewBox: "-7 -7 14 14" }, svg("rect", { x: -5, y: -5, width: 10, height: 10, rx: 2, fill: "var(--ink)" })), "changed table"));
    for (const s of present) legend.append(el("span", {}, glyph(s), SEV_LABEL[s]));
    legend.append(el("span", { class: "faint", text: "Edges follow each model's path. Click a model to trace it." }));
    highlight(state.focus, false);
  }

  function highlight(model, scroll) {
    const tree = document.getElementById("tree");
    const E = tree._edges || {}, N = tree._nodes || {}, B = tree._by || {};
    Object.values(E).forEach((e) => e.classList.remove("hot"));
    Object.values(N).forEach((n) => n.classList.remove("hot", "on"));
    document.querySelectorAll(".item").forEach((it) => it.classList.toggle("on", it.dataset.model === model));
    if (!model || !B[model]) { tree.classList.remove("focus"); return; }
    tree.classList.add("focus");
    const path = B[model].path;
    for (const k of path) {
      if (E[k]) E[k].classList.add("hot");
      if (N[k]) N[k].classList.add("hot");
    }
    if (N[model]) N[model].classList.add("on");
    if (scroll) {
      const it = document.querySelector(`.item[data-model="${CSS.escape(model)}"]`);
      if (it) it.scrollIntoView({ block: "nearest", behavior: "smooth" });
    }
  }
  function select(model, scroll) {
    state.focus = state.focus === model ? null : model;
    highlight(state.focus, scroll && !!state.focus);
  }

  // ---- list ---------------------------------------------------------------
  function renderList(ci) {
    const list = document.getElementById("list");
    list.textContent = "";
    const A = [...ci.affected].sort((x, y) => x.distance - y.distance || SEV_RANK[y.severity] - SEV_RANK[x.severity] || Kumo.short(x.model).localeCompare(Kumo.short(y.model)));
    if (!A.length) {
      list.append(el("p", { class: "muted small", text: "No affected models to list. See the safety note above: an empty result is not proof that nothing outside the project reads it." }));
      return;
    }
    let d = -1;
    for (const a of A) {
      if (a.distance !== d) {
        d = a.distance;
        const n = A.filter((x) => x.distance === d).length;
        list.append(el("div", { class: "lgroup" }, el("h3", { text: plural(d, "step") + " away" }), el("span", { class: "faint small", text: plural(n, "model") })));
      }
      const it = el("div", { class: "item", "data-model": a.model, tabindex: "0", role: "button",
        onclick: () => select(a.model, false),
        onkeydown: (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(a.model, false); } },
        onmouseenter: () => highlight(a.model, false),
        onmouseleave: () => highlight(state.focus, false),
      });
      it.append(el("div", { class: "head" }, glyph(a.severity), el("span", { class: "name", text: Kumo.short(a.model) }),
        el("span", { class: "sev", text: "· " + SEV_LABEL[a.severity] })));
      it.append(el("div", { class: "why" }, el("span", { class: "faint", text: "via " + a.via.replace(/_/g, " ") + ": " }), VIA[a.via] || ""));
      const ul = el("ul", { class: "why" });
      for (const r of a.reasons) ul.append(el("li", { text: shortText(r) }));
      it.append(ul);
      if (a.columns.length) {
        const cols = el("div", { class: "cols" }, el("span", { class: "faint small", text: "Columns:" }));
        for (const c of a.columns) cols.append(el("code", { text: c }));
        it.append(cols);
      }
      const path = el("div", { class: "path" });
      a.path.forEach((k, i) => { if (i) path.append(" ", el("i", { text: "→" }), " "); path.append(el("span", { text: Kumo.short(k) })); });
      it.append(path);
      list.append(it);
    }
    highlight(state.focus, false);
  }

  // ---- hash state ---------------------------------------------------------
  function readHash() {
    const h = new URLSearchParams(location.hash.slice(1));
    if (h.get("t") && I.tables[h.get("t")]) {
      state.table = h.get("t");
      state.column = h.get("c") || "";
      state.kind = h.get("k") || (state.column ? "drop_column" : "drop_table");
      if (!["drop_table", "drop_column", "change_expression"].includes(state.kind)) state.kind = "drop_column";
    }
  }
  function writeHash() {
    const h = new URLSearchParams({ t: state.table, c: state.column, k: state.kind });
    try { history.replaceState(null, "", "#" + h.toString()); } catch (e) { /* file: or sandbox */ }
  }

  render();
})();
