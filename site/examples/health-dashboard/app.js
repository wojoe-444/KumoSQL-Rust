/* Example 21: Project health. Every figure is computed from window.KUMO at load. */
(function () {
  "use strict";
  const K = Kumo.data, P = Kumo.project, L = K.lineage, T = K.tables, C = K.checks, I = K.impact;
  const el = Kumo.el, svg = Kumo.svg, esc = Kumo.esc;
  const models = Object.keys(P.models);
  const sources = Object.keys(P.sources);
  const $ = (s) => document.querySelector(s);
  const count = (arr) => arr.reduce((m, x) => ((m[x] = (m[x] || 0) + 1), m), {});
  const pct = (a, b) => (b ? Math.round((100 * a) / b) : 0);
  const link = (slug) => "../" + slug + "/index.html";
  const TITLES = {
    "pipeline-dag": "Pipeline DAG", "dataset-sankey": "Dataset Sankey", "dependency-matrix": "Dependency matrix",
    "domain-swimlanes": "Domain swimlanes", "build-waves": "Build waves", "column-explorer": "Column explorer",
    "trace-cards": "Trace cards", "table-column-sankey": "Table-column Sankey", "transform-mix": "Transform mix",
    "source-coverage": "Source coverage", "blast-radius": "Blast radius", "impact-heatmap": "Impact heatmap",
    "pr-comment": "PR comment", "fragility-ranking": "Fragility ranking", "dead-columns": "Dead columns",
    "data-catalog": "Data catalog", "table-explainer": "Table explainer", "grain-map": "Grain map",
    "join-graph": "Join graph", "row-filters": "Row filters", "definition-conflicts": "Definition conflicts",
    "text-reports": "Text reports", "annotated-sql": "Annotated SQL", "warehouse-brief": "Warehouse brief",
  };

  /* ---------- tooltip ---------- */
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function place(x, y) {
    const r = tip.getBoundingClientRect();
    let left = x + 14, top = y + 14;
    if (left + r.width > innerWidth - 8) left = Math.max(8, x - r.width - 14);
    if (top + r.height > innerHeight - 8) top = Math.max(8, y - r.height - 14);
    tip.style.left = left + "px";
    tip.style.top = top + "px";
  }
  function bindTip(node, html) {
    node.setAttribute("tabindex", "0");
    node.addEventListener("mouseenter", (e) => { tip.innerHTML = html(); tip.hidden = false; place(e.clientX, e.clientY); });
    node.addEventListener("mousemove", (e) => place(e.clientX, e.clientY));
    node.addEventListener("mouseleave", () => { tip.hidden = true; });
    node.addEventListener("focus", () => { const r = node.getBoundingClientRect(); tip.innerHTML = html(); tip.hidden = false; place(r.right, r.top); });
    node.addEventListener("blur", () => { tip.hidden = true; });
  }

  /* ---------- derived numbers ---------- */
  const kinds = count(models.map((k) => P.models[k].kind));
  const unreadSources = sources.filter((k) => !(P.downstream[k] || []).length);
  const terminalModels = models.filter((k) => !(P.downstream[k] || []).length);
  const explain = L.explain;
  const status = count(explain.map((e) => e.lineage.status));
  const unresolved = explain.filter((e) => e.lineage.status === "unknown");
  const transforms = count(explain.map((e) => e.lineage.transform));
  const reportComplete = L.report.filter((r) => r.complete).length;
  const dead = L.dead_columns || {};
  const deadCount = Object.values(dead).reduce((n, a) => n + a.length, 0);
  const deadModels = Object.keys(dead).filter((k) => dead[k].length);
  const conflicts = C.project_checks.counts.findings;
  const profiles = T.profiles;
  const grainStatus = count(models.map((k) => (profiles[k] ? profiles[k].grain.status : "missing")));
  const unknownGrain = models.filter((k) => profiles[k] && profiles[k].grain.status === "unknown");
  const roleOf = (k) => (T.roles[k] ? T.roles[k].role : "unknown");
  const unknownRole = models.filter((k) => roleOf(k) === "unknown");
  const filters = Object.values(L.model_filters).flatMap((m) => m.rows || []);
  const matchesOnly = filters.filter((f) => f.effect === "matches_only");
  const reach = sources
    .filter((k) => I.tables[k])
    .map((k) => ({ k, n: I.tables[k].affected.length, breaks: I.tables[k].affected.filter((a) => a.severity === "breaks").length }))
    .sort((a, b) => b.n - a.n || b.breaks - a.breaks);
  const noSchema = sources.filter((k) => !P.sources[k].schema);

  /* ---------- KPI tiles ---------- */
  function meter(parts) {
    return el("div", { class: "meter", "aria-hidden": "true" },
      parts.filter((p) => p[0] > 0).map(([v, color]) => el("span", { style: "width:" + v + "%;background:" + color })));
  }
  const kpis = [
    { label: "Models", v: models.length, sub: (kinds.view || 0) + " views · " + (kinds.table || 0) + " tables · " + (kinds.assertion || 0) + " assertions", go: "pipeline-dag" },
    { label: "Sources", v: sources.length, sub: unreadSources.length + " declared sources nothing reads", m: [[pct(sources.length - unreadSources.length, sources.length), "var(--ink-2)"]], go: "source-coverage" },
    { label: "Model columns", v: explain.length, sub: "across " + models.length + " models, " + Object.keys(transforms).length + " transform kinds", go: "column-explorer" },
    { label: "Share traced", v: pct(status.traced || 0, explain.length), unit: "%", sub: (status.traced || 0) + " traced · " + (status.constant || 0) + " constants · " + (status.unknown || 0) + " unresolved",
      m: [[(100 * (status.traced || 0)) / explain.length, "var(--ok)"], [(100 * (status.constant || 0)) / explain.length, "var(--t-literal)"], [(100 * (status.unknown || 0)) / explain.length, "var(--t-unk)"]], go: "trace-cards" },
    { label: "Completeness", v: L.completeness.complete ? "Complete" : "Gaps", sub: (L.completeness.gaps || []).length + " analysis gaps · " + reportComplete + " of " + L.report.length + " column records complete",
      m: [[(100 * reportComplete) / L.report.length, "var(--ok)"]], go: "column-explorer" },
    { label: "Unused columns", v: deadCount, sub: "in " + deadModels.length + " models; nothing in the project reads them", m: [[(100 * deadCount) / explain.length, "var(--s-changes)"]], go: "dead-columns" },
    { label: "Definition conflicts", v: conflicts, sub: "column names defined differently in several models", go: "definition-conflicts" },
    { label: "Unknown grains", v: unknownGrain.length, unit: "/ " + models.length, sub: "models whose row identity KumoSQL cannot derive", m: [[(100 * unknownGrain.length) / models.length, "var(--s-changes)"]], go: "grain-map" },
    { label: "Unknown roles", v: unknownRole.length, unit: "/ " + models.length, sub: "models not classed as fact, dimension or bridge", m: [[(100 * unknownRole.length) / models.length, "var(--s-maybe)"]], go: "data-catalog" },
  ];
  const kp = $("#kpis");
  for (const k of kpis) {
    kp.append(el("a", { class: "kpi", href: link(k.go), "aria-label": k.label + ": " + k.v + (k.unit || "") + ". " + k.sub },
      el("span", { class: "label" }, k.label),
      el("span", { class: "v" }, String(k.v), k.unit ? el("small", null, k.unit) : null),
      el("span", { class: "sub" }, k.sub),
      k.m ? meter(k.m) : null));
  }

  /* ---------- charts ---------- */
  const width = (id) => Math.max(300, $(id).clientWidth);

  function drawTransform() {
    const host = $("#c-transform");
    host.textContent = "";
    const rows = Object.entries(transforms).sort((a, b) => b[1] - a[1]);
    const W = width("#c-transform"), rowH = 30, labW = 104, numW = 70;
    const max = rows[0][1];
    const plotW = W - labW - numW;
    const s = svg("svg", { viewBox: "0 0 " + W + " " + rows.length * rowH, width: W, height: rows.length * rowH, role: "img", "aria-label": "Bar chart of model columns by lineage transform" });
    rows.forEach(([t, n], i) => {
      const y = i * rowH;
      const w = Math.max(3, (plotW * n) / max);
      const g = svg("g", { class: "hit", role: "listitem", "aria-label": t + ": " + n + " columns" },
        svg("rect", { class: "bg", x: 0, y: y + 1, width: W, height: rowH - 2, rx: 4, fill: "transparent" }),
        svg("text", { x: 0, y: y + rowH / 2 + 4.5, "font-size": 13, fill: "var(--ink-2)" }, t),
        svg("rect", { x: labW, y: y + 8, width: w, height: rowH - 16, rx: 3, fill: Kumo.transformColor(t) }),
        svg("text", { x: labW + w + 8, y: y + rowH / 2 + 4.5, "font-size": 13, fill: "var(--ink)", "font-weight": 600 }, String(n)),
        svg("text", { x: labW + w + 8 + String(n).length * 8 + 6, y: y + rowH / 2 + 4.5, "font-size": 12, fill: "var(--ink-3)" }, pct(n, explain.length) + "%"));
      bindTip(g, () => {
        const ex = explain.filter((e) => e.lineage.transform === t).slice(0, 4);
        return "<b>" + esc(t) + "</b> · " + n + " columns (" + pct(n, explain.length) + "%)<br>" +
          ex.map((e) => '<span class="mono small">' + esc(Kumo.table(e.column.table) + "." + e.column.column) + "</span>" +
            (e.lineage.expression ? ' <span class="faint small">= ' + esc(String(e.lineage.expression).slice(0, 48)) + "</span>" : "")).join("<br>");
      });
      s.append(g);
    });
    host.append(s);
    $("#cap-tr").textContent = explain.length + " model columns from lineage.explain. " + pct(transforms.passthrough || 0, explain.length) + "% pass straight through; " + (transforms.unknown || 0) + " are unresolved.";
  }

  const modelDatasets = [];
  for (const k of P.topological_order) if (P.models[k] && !modelDatasets.includes(Kumo.dataset(k))) modelDatasets.push(Kumo.dataset(k));
  const KIND_ORDER = ["table", "incremental", "view", "assertion", "operation"];

  function kindMark(kind, x, y, size, color) {
    const h = size / 2;
    if (kind === "view") return svg("rect", { x: x + 1, y: y + 1, width: size - 2, height: size - 2, rx: 3, fill: "var(--panel)", stroke: color, "stroke-width": 2 });
    if (kind === "assertion") return svg("path", { d: "M" + (x + h) + " " + y + " L" + (x + size) + " " + (y + h) + " L" + (x + h) + " " + (y + size) + " L" + x + " " + (y + h) + "Z", fill: color });
    return svg("rect", { x, y, width: size, height: size, rx: 3, fill: color });
  }

  function drawDatasets() {
    const host = $("#c-dataset");
    host.textContent = "";
    const W = width("#c-dataset"), rowH = 34, size = 18, gap = 6;
    const labW = Math.min(170, W * 0.42);
    const s = svg("svg", { viewBox: "0 0 " + W + " " + modelDatasets.length * rowH, width: W, height: modelDatasets.length * rowH, role: "img", "aria-label": "Unit chart of models per dataset, shaped by kind" });
    modelDatasets.forEach((ds, i) => {
      const y = i * rowH;
      const ms = models.filter((k) => Kumo.dataset(k) === ds)
        .sort((a, b) => KIND_ORDER.indexOf(P.models[a].kind) - KIND_ORDER.indexOf(P.models[b].kind) || a.localeCompare(b));
      const color = Kumo.datasetColor(ds);
      s.append(svg("circle", { cx: 5, cy: y + rowH / 2, r: 4.5, fill: color }));
      s.append(svg("text", { x: 16, y: y + rowH / 2 + 4.5, "font-size": 13, fill: "var(--ink-2)" }, ds.length * 7.2 > labW - 22 ? ds.slice(0, Math.floor((labW - 22) / 7.2) - 1) + "…" : ds));
      ms.forEach((k, j) => {
        const x = labW + j * (size + gap);
        const m = P.models[k];
        const g = svg("g", { class: "hit", "aria-label": Kumo.short(k) + ", " + m.kind + ", " + m.output_columns.length + " columns" },
          svg("rect", { x: x - 2, y: y + (rowH - size) / 2 - 2, width: size + 4, height: size + 4, fill: "transparent" }),
          kindMark(m.kind, x, y + (rowH - size) / 2, size, color));
        bindTip(g, () => "<b>" + esc(Kumo.short(k)) + "</b><br>" + esc(m.kind) + " · " + m.output_columns.length + " columns · read by " +
          (P.downstream[k] || []).length + (m.description ? '<br><span class="muted small">' + esc(m.description.slice(0, 140)) + (m.description.length > 140 ? "…" : "") + "</span>" : ""));
        s.append(g);
      });
      s.append(svg("text", { x: labW + ms.length * (size + gap) + 4, y: y + rowH / 2 + 4.5, "font-size": 12.5, fill: "var(--ink-3)" }, String(ms.length)));
    });
    host.append(s);
    const lg = $("#lg-ds");
    lg.textContent = "";
    const mk = (kind) => { const t = svg("svg", { width: 12, height: 12, viewBox: "0 0 18 18", "aria-hidden": "true" }); t.append(kindMark(kind, 0, 0, 18, "var(--ink-2)")); return t; };
    for (const kd of KIND_ORDER.filter((k) => kinds[k])) lg.append(el("span", null, mk(kd), kd + " (" + kinds[kd] + ")"));
    lg.append(el("span", { class: "faint" }, "Color = dataset"));
    $("#cap-ds").textContent = models.length + " models in " + modelDatasets.length + " datasets, inputs first. Hover a mark for the model.";
  }

  function stackedBar(hostId, segs, total, ariaLabel) {
    const host = $(hostId);
    host.textContent = "";
    const W = width(hostId), H = 30;
    const s = svg("svg", { viewBox: "0 0 " + W + " " + (H + 22), width: W, height: H + 22, role: "img", "aria-label": ariaLabel });
    let x = 0;
    const live = segs.filter((sg) => sg.n > 0);
    live.forEach((sg, i) => {
      const w = (W * sg.n) / total - (i < live.length - 1 ? 2 : 0);
      const g = svg("g", { class: "hit", "aria-label": sg.label + ": " + sg.n },
        svg("rect", { x, y: 0, width: Math.max(2, w), height: H, rx: 4, fill: sg.color, "fill-opacity": sg.op == null ? 1 : sg.op }));
      if (w > 26) g.append(svg("text", { x: x + w / 2, y: H / 2 + 4.5, "text-anchor": "middle", "font-size": 12.5, "font-weight": 600, fill: "var(--paper)" }, String(sg.n)));
      bindTip(g, sg.tip);
      s.append(g);
      x += w + 2;
    });
    s.append(svg("text", { x: 0, y: H + 17, "font-size": 11.5, fill: "var(--ink-3)" }, "0"));
    s.append(svg("text", { x: W, y: H + 17, "font-size": 11.5, fill: "var(--ink-3)", "text-anchor": "end" }, total + " models"));
    host.append(s);
  }

  function legend(id, items) {
    const lg = $(id);
    lg.textContent = "";
    for (const it of items) lg.append(el("span", null, el("i", { style: "background:" + it.color + ";opacity:" + (it.op == null ? 1 : it.op) }), it.label));
  }

  function drawGrain() {
    const reasons = count(unknownGrain.map((k) => (profiles[k].grain.reason || "unstated").split(":")[0]));
    const derived = models.filter((k) => profiles[k] && profiles[k].grain.status === "derived");
    const declared = models.filter((k) => profiles[k] && profiles[k].grain.status === "declared");
    const names = (ks) => ks.map((k) => esc(Kumo.short(k))).join("<br>");
    const RS = Object.entries(reasons).sort((a, b) => b[1] - a[1]);
    const ops = [1, 0.7, 0.45, 0.3];
    const segs = [
      { label: "derived", n: derived.length, color: "var(--ok)", tip: () => "<b>Derived</b> from GROUP BY / DISTINCT keys · " + derived.length + "<br>" + names(derived) },
      { label: "declared", n: declared.length, color: "var(--t-rename)", tip: () => "<b>Declared</b> · " + declared.length + "<br>" + names(declared) },
    ].concat(RS.map(([r, n], i) => {
      const ks = unknownGrain.filter((k) => (profiles[k].grain.reason || "unstated").split(":")[0] === r);
      return { label: "unknown: " + r.replace(/_/g, " "), n, color: "var(--s-changes)", op: ops[i] || 0.3,
        tip: () => "<b>Unknown</b> · " + esc(r.replace(/_/g, " ")) + " · " + n + "<br>" + names(ks) };
    }));
    stackedBar("#c-grain", segs, models.length, "Grain status of the models");
    legend("#lg-gr", segs.filter((s) => s.n).map((s) => ({ color: s.color, op: s.op, label: s.label + " (" + s.n + ")" })));
    const claims = Object.keys(T.grain_claims || {}).length;
    $("#cap-gr").textContent = derived.length + " of " + models.length + " models have a derived grain; " + unknownGrain.length + " are unknown, split by the reason KumoSQL gives. " +
      claims + " grains are also claimed outside the SQL (Malloy primary keys).";
  }

  function drawRoles() {
    const host = $("#c-role");
    host.textContent = "";
    const ROLES = ["fact", "dimension", "bridge", "unknown"];
    const CONF = ["high", "medium", "low"];
    const OP = { high: 1, medium: 0.65, low: 0.35 };
    const W = width("#c-role"), rowH = 34, labW = 92;
    const by = {};
    for (const k of models) { const r = T.roles[k] || { role: "unknown", confidence: "low" }; ((by[r.role] = by[r.role] || {})[r.confidence] = (by[r.role][r.confidence] || [])).push(k); }
    const max = Math.max(...ROLES.map((r) => CONF.reduce((n, c) => n + ((by[r] || {})[c] || []).length, 0)));
    const plotW = W - labW - 40;
    const s = svg("svg", { viewBox: "0 0 " + W + " " + ROLES.length * rowH, width: W, height: ROLES.length * rowH, role: "img", "aria-label": "Models by inferred role and confidence" });
    ROLES.forEach((r, i) => {
      const y = i * rowH;
      s.append(svg("text", { x: 0, y: y + rowH / 2 + 4.5, "font-size": 13, fill: "var(--ink-2)" }, r));
      let x = labW, tot = 0;
      const color = r === "unknown" ? "var(--s-maybe)" : "var(--ink-2)";
      CONF.forEach((c) => {
        const ks = (by[r] || {})[c] || [];
        if (!ks.length) return;
        tot += ks.length;
        const w = (plotW * ks.length) / max - 2;
        const g = svg("g", { class: "hit", "aria-label": r + ", " + c + " confidence: " + ks.length },
          svg("rect", { x, y: y + 8, width: Math.max(3, w), height: rowH - 16, rx: 3, fill: color, "fill-opacity": OP[c] }));
        bindTip(g, () => "<b>" + esc(r) + "</b> · " + esc(c) + " confidence · " + ks.length + "<br>" +
          ks.map((k) => esc(Kumo.short(k)) + (T.roles[k] ? ' <span class="faint small">' + esc(T.roles[k].reason) + "</span>" : "")).join("<br>"));
        s.append(g);
        x += w + 2;
      });
      s.append(svg("text", { x: x + 6, y: y + rowH / 2 + 4.5, "font-size": 13, "font-weight": 600, fill: tot ? "var(--ink)" : "var(--ink-3)" }, String(tot)));
    });
    host.append(s);
    legend("#lg-ro", CONF.map((c) => ({ color: "var(--ink-2)", op: OP[c], label: c + " confidence" })).concat([{ color: "var(--s-maybe)", op: 0.35, label: "unknown role" }]));
    $("#cap-ro").textContent = "Inferred from how readers use each model (aggregation, join side, grain hints). No model declares a role.";
  }

  function drawAll() { drawTransform(); drawDatasets(); drawGrain(); drawRoles(); }
  drawAll();
  let rt = 0, lastW = innerWidth;
  addEventListener("resize", () => { if (innerWidth === lastW) return; lastW = innerWidth; clearTimeout(rt); rt = setTimeout(drawAll, 120); });

  /* ---------- issues ---------- */
  const top = reach[0];
  const grainReasons = count(unknownGrain.map((k) => (profiles[k].grain.reason || "unstated").split(":")[0].replace(/_/g, " ")));
  const ex0 = (C.project_checks.groups[0] || {}).examples || [];
  const issues = [
    { m: conflicts, unit: "findings", prio: "high", title: "Column names mean different things in different models",
      p: "project_checks found " + conflicts + " column names defined in more than one way, for example station_name and reported_days. Readers who join or compare these columns by name get mismatched numbers. " + (C.project_checks.groups[0] ? C.project_checks.groups[0].fix : ""),
      ex: ex0[0] ? ex0[0].slice(0, 120) + (ex0[0].length > 120 ? "…" : "") : null,
      links: ["definition-conflicts", "text-reports", "data-catalog"] },
    { m: top.n, unit: "models reached", prio: "high", title: "Riskiest source: " + Kumo.short(top.k),
      p: "Dropping " + Kumo.short(top.k) + " affects " + top.n + " of " + models.length + " models, " + top.breaks + " of which break outright. Next: " +
        reach.slice(1, 4).map((r) => Kumo.short(r.k) + " (" + r.n + ")").join(", ") + ". Changes to these sources deserve a review gate.",
      links: ["blast-radius", "impact-heatmap", "fragility-ranking", "pr-comment"] },
    { m: unknownGrain.length, unit: "of " + models.length + " grains", prio: "high", title: "Row identity is unknown for over half of the models",
      p: "KumoSQL could not derive which columns identify a row: " + Object.entries(grainReasons).map(([r, n]) => n + " × " + r).join(", ") + ". Without a grain, joins on these tables can silently multiply rows.",
      links: ["grain-map", "table-explainer", "join-graph"] },
    { m: deadCount, unit: "columns", prio: "medium", title: "Unused columns in " + deadModels.length + " models",
      p: "Nothing in the project reads these columns. The largest group is in " + Kumo.short(deadModels.slice().sort((a, b) => dead[b].length - dead[a].length)[0]) + " (" +
        Math.max(...deadModels.map((k) => dead[k].length)) + "). Some may feed dashboards outside the project, so confirm before removing them.",
      links: ["dead-columns", "column-explorer"] },
    { m: matchesOnly.length, unit: "outer-join filters", prio: "medium", title: "Join conditions that keep unmatched rows",
      p: matchesOnly.length + " of " + filters.length + " row conditions are outer joins (effect matches_only): unmatched rows survive with NULLs instead of being dropped, which shifts counts and averages downstream.",
      links: ["row-filters", "join-graph"] },
    { m: unresolved.length, unit: "unresolved columns", prio: "medium", title: "Columns KumoSQL could not trace",
      p: "Their lineage stops at an unresolved column: " + unresolved.map((e) => Kumo.table(e.column.table) + "." + e.column.column).join(", ") + ". " + (status.constant || 0) + " more are constants with no upstream, which is expected.",
      links: ["trace-cards", "column-explorer", "annotated-sql"] },
    { m: unreadSources.length, unit: "unread sources", prio: "low", title: "Declared sources nothing reads",
      p: unreadSources.length + " of " + sources.length + " declarations feed no model: " + unreadSources.map(Kumo.short).slice(0, 6).join(", ") + (unreadSources.length > 6 ? " and " + (unreadSources.length - 6) + " more" : "") + ". Prune them or document why they stay.",
      links: ["source-coverage", "dataset-sankey"] },
    { m: terminalModels.length, unit: "end models", prio: "low", title: "Models at the end of the pipeline",
      p: terminalModels.length + " models are read by nothing in the project (" + terminalModels.filter((k) => P.models[k].kind === "assertion").length + " are assertions). These are the outputs people consume, or candidates for retirement.",
      links: ["pipeline-dag", "dependency-matrix", "build-waves", "domain-swimlanes"] },
    { m: unknownRole.length, unit: "unknown roles", prio: "low", title: "Models with no clear fact or dimension role",
      p: "Role inference found no agreeing signals for these models, and none declares a role. Declaring roles makes the catalog and the brief more useful.",
      links: ["data-catalog", "warehouse-brief"] },
    { m: noSchema.length, unit: "untyped sources", prio: "low", title: "Sources declared without column types",
      p: "Every source lists column names but no schema, so types cannot be checked. Lineage and transforms still work from the SQL alone.",
      links: ["table-column-sankey", "transform-mix"] },
  ];
  const PRIO = { high: "var(--s-breaks)", medium: "var(--s-changes)", low: "var(--s-maybe)" };
  const ul = $("#issues");
  for (const it of issues) {
    ul.append(el("li", null,
      el("span", { class: "n", "aria-hidden": "true" }),
      el("div", { class: "m" }, String(it.m), el("small", null, it.unit)),
      el("div", null,
        el("span", { class: "prio" }, el("b", { style: "background:" + PRIO[it.prio] }), it.prio + " priority"),
        el("h3", null, it.title),
        el("p", null, it.p),
        it.ex ? el("div", { class: "ex" }, it.ex) : null,
        el("div", { class: "links" }, it.links.map((s) => el("a", { href: link(s) }, TITLES[s] + " →"))))));
  }
})();
