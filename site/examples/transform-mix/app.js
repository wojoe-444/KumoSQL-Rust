/* Example 09: transform mix per model (lineage.explain), plus an investigation of the columns
 * whose transform is "unknown" while lineage.completeness says complete. */
(function () {
  "use strict";
  const K = window.KUMO, P = K.project, L = K.lineage, TR = K.traces;
  const { el, svg, esc, short } = Kumo;
  const TRANSFORMS = ["passthrough", "rename", "computed", "aggregated", "windowed", "literal", "union", "unknown"];
  const colLabel = (t, c) => short(t) + "." + c;

  // ---- counts ------------------------------------------------------------------------------
  const byModel = new Map();
  for (const k of Object.keys(P.models)) byModel.set(k, { key: k, cols: [], counts: Object.fromEntries(TRANSFORMS.map((t) => [t, 0])) });
  const all = { key: "*", cols: [], counts: Object.fromEntries(TRANSFORMS.map((t) => [t, 0])) };
  for (const e of L.explain) {
    const m = byModel.get(e.column.table);
    if (!m) continue;
    const t = TRANSFORMS.includes(e.lineage.transform) ? e.lineage.transform : "unknown";
    const rec = { table: e.column.table, column: e.column.column, l: e.lineage, t };
    m.cols.push(rec); m.counts[t]++;
    all.cols.push(rec); all.counts[t]++;
  }
  const logic = (m) => (m.counts.computed + m.counts.aggregated) / Math.max(1, m.cols.length);
  const models = [...byModel.values()].filter((m) => m.cols.length).sort((a, b) => logic(b) - logic(a) || b.cols.length - a.cols.length || short(a.key).localeCompare(short(b.key)));

  const state = { scale: "share", sel: { model: "*", t: "unknown" } };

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
  const tchip = (t) => el("span", { class: "tchip" }, el("i", { style: "background:" + Kumo.transformColor(t) }), t);
  const pct = (a, b) => Math.round((100 * a) / Math.max(1, b)) + "%";

  // ---- totals ------------------------------------------------------------------------------
  const totals = document.getElementById("totals");
  function renderTotals() {
    totals.replaceChildren(...TRANSFORMS.map((t) => {
      const b = el("button", { type: "button", class: "t", style: "cursor:pointer", "aria-pressed": String(state.sel.model === "*" && state.sel.t === t), "aria-label": all.counts[t] + " " + t + " columns in the project" },
        el("i", { style: "background:" + Kumo.transformColor(t) }), el("b", { text: String(all.counts[t]) }), el("span", { text: t }));
      if (state.sel.model === "*" && state.sel.t === t) b.style.borderColor = "var(--ink-2)";
      b.addEventListener("click", () => select("*", t));
      return b;
    }));
  }

  // ---- chart -------------------------------------------------------------------------------
  const chart = document.getElementById("chart");
  function renderChart() {
    const W = Math.max(300, chart.parentElement.clientWidth - 40);
    const stacked = W < 640;
    const LABW = stacked ? 0 : Math.min(332, Math.round(W * 0.42));
    const VALW = stacked ? 0 : 92;
    const BAR = 14, ROWH = stacked ? 40 : 24, TOPAX = 22, TOTH = stacked ? 48 : 34;
    const x0 = LABW, bw = W - LABW - VALW;
    const rows = [all, ...models];
    const H = TOPAX + TOTH + models.length * ROWH + 8;
    chart.replaceChildren();
    chart.setAttribute("viewBox", "0 0 " + W + " " + H);
    chart.setAttribute("width", W);
    chart.setAttribute("height", H);
    const maxN = Math.max(...models.map((m) => m.cols.length));
    const ticks = state.scale === "share" ? [0, 0.25, 0.5, 0.75, 1] : [0, 5, 10, 15].filter((v) => v <= maxN + 2);
    const xs = (v) => x0 + (state.scale === "share" ? v : v / maxN) * bw;
    // grid + axis labels (skip for the total row)
    for (const tk of ticks) {
      const x = xs(tk);
      chart.append(svg("line", { class: "grid", x1: x, x2: x, y1: TOPAX + TOTH - 6, y2: H - 4 }));
      chart.append(svg("text", { class: "ax", x, y: TOPAX - 8, "text-anchor": tk === 0 ? "start" : tk === ticks[ticks.length - 1] && state.scale === "share" ? "end" : "middle", text: state.scale === "share" ? Math.round(tk * 100) + "%" : String(tk) }));
    }
    chart.append(svg("line", { class: "sep", x1: 0, x2: W, y1: TOPAX + TOTH - 6, y2: TOPAX + TOTH - 6 }));
    rows.forEach((m, i) => {
      const isAll = m === all;
      const yRow = isAll ? TOPAX : TOPAX + TOTH + (i - 1) * ROWH;
      const barY = stacked ? yRow + 18 : yRow + (ROWH - BAR) / 2 - (isAll ? 4 : 0);
      const n = m.cols.length;
      // label
      if (stacked) {
        const full = isAll ? "All 220 model columns" : short(m.key);
        const room = Math.floor((W - 78) / 6.95);
        const lab = svg("text", { class: isAll ? "tot" : "ml", x: 0, y: yRow + 12 });
        lab.textContent = full.length > room ? full.slice(0, room - 1) + "…" : full;
        if (full.length > room) lab.append(svg("title", { text: full }));
        chart.append(lab);
        chart.append(svg("text", { class: "vl", x: W, y: yRow + 12, "text-anchor": "end", text: pct(m.counts.computed + m.counts.aggregated, n) + " · " + n }));
      } else {
        if (!isAll) chart.append(svg("circle", { cx: 5, cy: barY + BAR / 2, r: 4, fill: Kumo.datasetColor(m.key) }));
        const name = isAll ? "All 220 model columns" : short(m.key);
        const maxCh = Math.floor((LABW - 24) / 6.95);
        const lab = svg("text", { class: isAll ? "tot" : "ml", x: isAll ? 0 : 15, y: barY + BAR / 2 + 4, text: name.length > maxCh ? name.slice(0, maxCh - 1) + "…" : name });
        if (name.length > maxCh) lab.append(svg("title", { text: name }));
        chart.append(lab);
        chart.append(svg("text", { class: "vl", x: W, y: barY + BAR / 2 + 4, "text-anchor": "end", text: pct(m.counts.computed + m.counts.aggregated, n) + " · " + n }));
      }
      // segments
      const segs = TRANSFORMS.filter((t) => m.counts[t] > 0);
      const gaps = (segs.length - 1) * 2;
      const span = state.scale === "share" ? bw : (n / maxN) * bw;
      const usable = Math.max(0, span - gaps);
      let x = x0;
      for (const t of segs) {
        const c = m.counts[t];
        const w = Math.max(1.5, (c / n) * usable);
        const on = state.sel.model === m.key && state.sel.t === t;
        const r = svg("rect", {
          class: "sg" + (on ? " on" : ""), x, y: barY, width: w, height: isAll ? BAR + 6 : BAR, rx: 2, fill: Kumo.transformColor(t),
          tabindex: 0, role: "button", "aria-pressed": String(on),
          "aria-label": (isAll ? "Project" : short(m.key)) + ": " + c + " of " + n + " columns " + t,
        });
        const html = "<b>" + esc(isAll ? "All models" : short(m.key)) + "</b><br>" + c + " of " + n + " columns <b>" + esc(t) + "</b> (" + pct(c, n) + ")" + '<div class="faint" style="margin-top:3px">Click to list them</div>';
        r.addEventListener("mousemove", (ev) => showTip(html, ev.clientX, ev.clientY));
        r.addEventListener("mouseleave", hideTip);
        r.addEventListener("click", () => select(m.key, t));
        r.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); select(m.key, t); } });
        chart.append(r);
        x += w + 2;
      }
    });
    if (!stacked) {
      chart.append(svg("text", { class: "ax", x: W, y: TOPAX - 8, "text-anchor": "end", text: "logic share · cols" }));
    }
  }

  // ---- detail ------------------------------------------------------------------------------
  const detail = document.getElementById("detail");
  function renderDetail() {
    const { model, t } = state.sel;
    const m = model === "*" ? all : byModel.get(model);
    const cols = m.cols.filter((c) => c.t === t).sort((a, b) => short(a.table).localeCompare(short(b.table)) || a.column.localeCompare(b.column));
    const head = el("div", { style: "display:flex;gap:10px;align-items:center;flex-wrap:wrap" }, tchip(t), el("h2", { text: model === "*" ? "Across the project" : short(model) }));
    const sub = el("p", { class: "sub" }, cols.length + " of " + m.cols.length + " columns" + (model === "*" ? " in 26 models" : ""));
    const ul = el("ul", { class: "cols" });
    for (const c of cols) {
      const li = el("li", {});
      li.append(el("div", { class: "cn" }, c.column));
      if (model === "*") li.append(el("div", { class: "tb" }, short(c.table)));
      if (c.l.status !== "traced") li.append(el("div", { class: "warn small" }, "status " + c.l.status + (c.l.reason ? " · " + c.l.reason : "")));
      if (c.l.expression && c.l.expression !== c.column) li.append(el("pre", {}, el("code", { text: c.l.expression })));
      if (c.l.steps && c.l.steps.length) li.append(el("div", { class: "src" }, "Steps: ", ...c.l.steps.map((s, i) => [i ? "; " : "", s.scope + " ", el("code", { text: s.expression || s.reference || "" })])));
      const srcs = c.l.sources || [];
      li.append(el("div", { class: "src" }, srcs.length ? ["From ", ...srcs.map((s, i) => [i ? ", " : "", el("code", { text: colLabel(s.table, s.column) })])].flat() : el("span", { class: "faint" }, "No source columns")));
      ul.append(li);
    }
    if (!cols.length) ul.append(el("li", { class: "faint" }, "No columns."));
    detail.replaceChildren(head, sub, ul);
  }

  function select(model, t) {
    state.sel = { model, t };
    hideTip();
    renderTotals(); renderChart(); renderDetail();
  }

  const scaleBtns = [...document.querySelectorAll("[data-scale]")];
  for (const b of scaleBtns) b.addEventListener("click", () => { state.scale = b.dataset.scale; syncScale(); renderChart(); });
  function syncScale() { for (const b of scaleBtns) b.setAttribute("aria-pressed", String(b.dataset.scale === state.scale)); }
  let rt;
  window.addEventListener("resize", () => { clearTimeout(rt); rt = setTimeout(renderChart, 120); });

  // ---- unknown investigation ---------------------------------------------------------------
  const unknownCols = all.cols.filter((c) => c.t === "unknown");
  const incompleteTraces = Object.entries(TR.pipeline).filter(([, tr]) => !tr.complete);
  const comp = L.completeness || {};
  const flags = document.getElementById("flags");
  flags.append(
    el("div", { class: "flag" }, el("b", {}, "lineage.completeness"),
      el("code", { text: "complete: " + comp.complete }), ", ", el("code", { text: "gaps: " + JSON.stringify(comp.gaps || []) }), ", ",
      el("code", { text: "assets_not_analyzed: " + comp.assets_not_analyzed })),
    el("div", { class: "flag" }, el("b", {}, "lineage.explain"),
      unknownCols.length + " of 220 columns have ", el("code", { text: "status: unknown" }), " with reason ",
      el("code", { text: [...new Set(unknownCols.map((c) => c.l.reason))].join(", ") })),
    el("div", { class: "flag" }, el("b", {}, "traces.pipeline"),
      incompleteTraces.length + " of 220 traces have ", el("code", { text: "complete: false" }), ". Each one reaches one of those " + unknownCols.length + " columns."));

  const keyOf = (c) => short(c.table) + "." + c.column;
  const traceHits = (c) => incompleteTraces.filter(([, tr]) => tr.unknown.some((u) => u.node === c.table && u.column === c.column)).map(([k]) => k);
  const CAUSES = [
    {
      title: "DATE_TRUNC(…, MONTH): the date part read as a column",
      cols: ["cta_analytics.bus_route_ridership_monthly.month_start", "cta_analytics.rail_station_ridership_monthly.month_start", "finance_reporting.vendor_spend_monthly.report_month"],
      body: () => {
        const sys = all.cols.find((c) => keyOf(c) === "cta_analytics.system_ridership_monthly.month_start");
        const phantom = sys && (sys.l.sources || []).find((s) => s.column === "MONTH");
        const declared = phantom && P.sources[phantom.table] && (P.sources[phantom.table].columns || []).includes("MONTH");
        const ps = [
          el("p", {}, "All three are ", el("code", { text: "DATE_TRUNC(<date>, MONTH)" }), ". The date argument does resolve: two of the three list it in ", el("code", { text: "sources" }), ". The record is still marked ", el("code", { text: "unresolved_column" }), "."),
        ];
        if (sys && phantom) ps.push(el("p", {}, "The same expression in ", el("code", { text: "system_ridership_monthly.month_start" }), " comes out ", el("code", { text: sys.t }), ", with a source column ", el("code", { text: short(phantom.table) + ".MONTH" }), ". That source " + (declared ? "does" : "does not") + " declare a MONTH column. The phantom column then flows on into ", el("code", { text: "ridership_monthly_by_mode.month_start" }), "."));
        ps.push(el("p", {}, el("b", {}, "Our reading: "), "KumoSQL parses the ", el("code", { text: "MONTH" }), " date part as a column reference. Where the FROM clause holds one declared source, that column is attributed to the source. Where it reads only models, whose columns are known, or several sources, the column cannot be placed and stays unresolved."));
        return ps;
      },
    },
    {
      title: "Unqualified columns in a join of two declared sources",
      cols: ["ops_reporting.incident_summary.avg_resolution_minutes", "ops_reporting.incident_summary.high_severity_incidents", "ops_reporting.incident_summary.unresolved_incidents"],
      body: () => {
        const inc = P.sources["monorail-sample.service_ops.incidents"], rt = P.sources["monorail-sample.cta_gtfs.routes"];
        const names = ["severity", "status", "resolution_minutes"];
        const inInc = inc ? names.filter((n) => inc.columns.includes(n)) : [];
        const inRt = rt ? names.filter((n) => rt.columns.includes(n)) : [];
        const mcp = TR.mcp["monorail-sample.ops_reporting_company_dev.incident_summary.avg_resolution_minutes"];
        const why = mcp && mcp.hops && mcp.hops[0] && mcp.hops[0].reason;
        return [
          el("p", {}, "The model reads ", el("code", { text: "service_ops.incidents i JOIN cta_gtfs.routes r USING (route_id)" }), " and aggregates ", ...names.map((n, i) => [i ? ", " : "", el("code", { text: n })]), " without a table prefix."),
          el("p", {}, "The source declarations list " + (inInc.length === names.length ? "all three" : inInc.join(", ") || "none") + " on ", el("code", { text: "service_ops.incidents" }), " and " + (inRt.length ? inRt.join(", ") : "none") + " on ", el("code", { text: "cta_gtfs.routes" }), ". Both sources have ", el("code", { text: "schema: null" }), "." + (why ? " The MCP answer gives the reason as “" + why + "”." : "")),
          el("p", {}, el("b", {}, "Our reading: "), "KumoSQL does not use the declared column lists to decide which of two sources owns an unqualified name, so it leaves these columns unresolved. Writing ", el("code", { text: "i.severity" }), " and so on would remove the ambiguity. As a side effect, ", el("code", { text: "impact.columns" }), " lists those three source columns only as row conditions (", el("code", { text: "condition_only" }), ")."),
        ];
      },
    },
    {
      title: "An ARRAY subquery over UNNEST of STRUCT literals",
      cols: ["cta_staging.dim_rail_station.lines"],
      body: () => {
        const c = all.cols.find((x) => keyOf(x) === "cta_staging.dim_rail_station.lines");
        const fv = c && (c.l.filters || []).find((f) => f.effect === "feeds_value");
        return [
          el("p", {}, el("code", { text: "lines" }), " is ", el("code", { text: "ARRAY(SELECT line FROM UNNEST([STRUCT('Red' AS line, red AS serves_station), …]) WHERE serves_station)" }), ". Its ", el("code", { text: "sources" }), " list is empty." +
            (fv ? " KumoSQL did record the inner condition " : ""), fv ? el("code", { text: fv.condition }) : "", fv ? [" as ", el("code", { text: fv.effect }), " with ", el("code", { text: "columns_complete: " + fv.columns_complete }), "."] : ""),
          el("p", {}, el("b", {}, "Our reading: "), el("code", { text: "line" }), " and ", el("code", { text: "serves_station" }), " are fields of literal structs, built from the outer CTE's ", el("code", { text: "red" }), " … ", el("code", { text: "orange" }), " flags. KumoSQL does not follow names through that correlated UNNEST. So the eight ", el("code", { text: "cta.l_stops" }), " line flags only show up as conditions. The gap then spreads: ", el("code", { text: "lines" }), " is passed into the station STRUCT in ", el("code", { text: "rail_station_ridership_monthly" }), ". Struct fields share the struct's lineage, so every field of it has an incomplete trace."),
        ];
      },
    },
  ];
  const covered = new Set(CAUSES.flatMap((c) => c.cols));
  const leftovers = unknownCols.filter((c) => !covered.has(keyOf(c)));
  if (leftovers.length) CAUSES.push({ title: "Other unresolved columns", cols: leftovers.map(keyOf), body: () => [el("p", {}, "These are not covered by the analysis above.")] });

  const causesEl = document.getElementById("causes");
  for (const cause of CAUSES) {
    const cols = cause.cols.map((k) => unknownCols.find((c) => keyOf(c) === k)).filter(Boolean);
    if (!cols.length) continue;
    const left = el("div", {}, el("h3", {}, el("span", { class: "n" }, String(cols.length)), cause.title), ...cause.body());
    const tbl = el("table", { class: "data" });
    tbl.append(el("thead", {}, el("tr", {}, el("th", {}, "Column"), el("th", {}, "Expression"), el("th", {}, "Sources KumoSQL kept"), el("th", { class: "num" }, "Incomplete traces"))));
    const tb = el("tbody", {});
    for (const c of cols) {
      const hits = traceHits(c);
      tb.append(el("tr", {},
        el("td", {}, el("code", { text: keyOf(c) })),
        el("td", {}, el("code", { text: c.l.expression || "" })),
        el("td", {}, (c.l.sources || []).length ? (c.l.sources || []).map((s, i) => [i ? ", " : "", el("code", { text: colLabel(s.table, s.column) })]).flat() : el("span", { class: "faint" }, "none")),
        el("td", { class: "num", title: hits.map((h) => h.replace(/^[^.]+\./, "").replace("_company_dev", "")).join("\n") }, String(hits.length))));
    }
    tbl.append(tb);
    causesEl.append(el("div", { class: "cause" }, left, el("div", { style: "overflow-x:auto" }, tbl)));
  }
  causesEl.append(el("p", { class: "small muted", style: "margin-top:14px;max-width:80ch" },
    el("b", {}, "Our reading of completeness: "), el("code", { text: "lineage.completeness" }),
    " reports whether every asset was parsed and analyzed (all four views are true and no asset was skipped). It does not report whether every column resolved. For that, check each column's ", el("code", { text: "status" }), " and ", el("code", { text: "reason" }), " in ", el("code", { text: "explain_lineage" }), ", or the trace's ", el("code", { text: "complete" }), " flag."));

  syncScale();
  select("*", "unknown");
})();
