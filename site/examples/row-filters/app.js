/* Example 20: Where rows are filtered. */
(function () {
  "use strict";
  const Ku = window.Kumo, K = window.KUMO, P = K.project, L = K.lineage, TK = window.TK;
  const el = Ku.el, S = Ku.svg, esc = Ku.esc;
  const KINDS = ["where", "join", "having", "qualify", "exists"];
  const KNAME = { where: "WHERE", join: "JOIN", having: "HAVING", qualify: "QUALIFY", exists: "EXISTS", in_subquery: "IN (subquery)" };
  const EFFECTS = ["limits_rows", "matches_only", "excludes_rows", "feeds_value"];

  const rowsOf = (k) => ((L.model_filters[k] || {}).rows) || [];
  const all = [];
  for (const k of Object.keys(P.models)) rowsOf(k).forEach((r, i) => all.push({ model: k, r, i }));

  /* ---- kind totals ---- */
  const kindsEl = document.getElementById("kinds");
  const kinds = KINDS.concat([...new Set(all.map((x) => x.r.kind))].filter((k) => !KINDS.includes(k)));
  for (const kd of kinds) {
    const xs = all.filter((x) => x.r.kind === kd);
    const bar = el("div", { class: "bar" });
    for (const e of EFFECTS) { const n = xs.filter((x) => x.r.effect === e).length; if (n) bar.append(el("span", { style: "flex:" + n + ";background:" + TK.effect(e).color, title: n + " " + TK.effect(e).label })); }
    kindsEl.append(el("div", { class: "kstat" + (xs.length ? "" : " zero") },
      el("div", { class: "v" }, el("span", { class: "kbadge", style: "background:" + (xs.length ? "var(--ink-2)" : "var(--ink-3)"), text: TK.KIND[kd] || "?" }), String(xs.length)),
      el("div", { class: "k", text: (KNAME[kd] || kd) + (xs.length ? " in " + new Set(xs.map((x) => x.model)).size + " models" : ": none in this project") }),
      xs.length ? bar : null));
  }

  /* ---- legend ---- */
  const legend = document.getElementById("legend");
  const usedFx = EFFECTS.filter((e) => all.some((x) => x.r.effect === e));
  legend.append(...usedFx.map((e) => el("span", { class: "sw", title: TK.effect(e).hint }, el("span", { class: "dot", style: "border-radius:2px;background:" + TK.effect(e).color }), TK.effect(e).label)),
    el("span", { class: "sw" }, el("span", { class: "kbadge", style: "background:var(--ink-3)", text: "W" }), "WHERE"),
    el("span", { class: "sw" }, el("span", { class: "kbadge", style: "background:var(--ink-3)", text: "J" }), "JOIN"),
    el("span", { class: "sw" }, el("span", { class: "kbadge", style: "background:var(--ink-3)", text: "E" }), "EXISTS"));

  /* ---- sink picker ---- */
  const sinkSel = document.getElementById("sink");
  const models = Object.keys(P.models);
  const outputs = models.filter((k) => !(P.downstream[k] || []).length);
  const og1 = el("optgroup", { label: "Outputs (nothing reads them)" }), og2 = el("optgroup", { label: "Other models" });
  const byName = (a, b) => Ku.short(a).localeCompare(Ku.short(b));
  outputs.sort(byName).forEach((k) => og1.append(el("option", { value: k, text: Ku.short(k) })));
  models.filter((k) => !outputs.includes(k)).sort(byName).forEach((k) => og2.append(el("option", { value: k, text: Ku.short(k) })));
  sinkSel.append(og1, og2);
  let sink = "monorail-sample.executive_reporting_company_dev.department_scorecard";
  if (!P.models[sink]) sink = outputs[0];

  /* ---- DAG ---- */
  const W = 200, H = 38;
  const keys = TK.allTables().filter((k) => !Ku.isSource(k) || (P.downstream[k] || []).length);
  const graph = TK.dag({
    keys, nodeW: W, nodeH: H, colGap: 34, rowGap: 6, pad: 12, groupGap: 6,
    ariaLabel: "Pipeline with row conditions per model",
    label: (k) => Ku.short(k) + ": " + rowsOf(k).length + " row conditions",
    onSelect: (k) => { if (P.models[k]) setSink(k); },
    onHover: (k, e) => {
      if (!k) return TK.tip.hide();
      const rs = rowsOf(k);
      let h = "<b>" + esc(Ku.short(k)) + "</b> <span class='faint'>" + esc(TK.kindOf(k)) + "</span>";
      if (Ku.isSource(k)) h += "<br><span class='faint'>Source: its own filters are not visible to the project.</span>";
      else if (!rs.length) h += "<br>No row conditions in its SQL.";
      else h += rs.slice(0, 6).map((r) => "<br><span style='color:" + TK.effect(r.effect).color + "'>■</span> " + esc(KNAME[r.kind] || r.kind) + " <code>" + esc(TK.fit(TK.sqlText(r.condition), 260, 12, true)) + "</code>").join("") + (rs.length > 6 ? "<br>…" : "");
      TK.tip.show(h, e);
    },
    drawNode: (g, k) => {
      const src = Ku.isSource(k);
      g.append(S("rect", { class: "box", width: W, height: src ? 24 : H, y: src ? (H - 24) / 2 : 0, rx: 6, style: src ? "stroke-dasharray:3 2" : "" }));
      g.append(S("rect", { x: 0, y: src ? (H - 24) / 2 : 0, width: 4, height: src ? 24 : H, rx: 2, style: "fill:" + Ku.datasetColor(k) }));
      if (src) { g.append(S("text", { x: 10, y: H / 2 + 4, text: TK.fit(Ku.short(k), W - 16, 11.5), style: "font-size:11.5px;fill:var(--ink-2)" })); return; }
      g.append(S("text", { x: 10, y: 15, text: TK.fit(Ku.table(k), W - 16, 12, false, 500), style: "font-weight:500" }));
      const rs = rowsOf(k);
      if (!rs.length) { g.append(S("text", { class: "cnt", x: 10, y: 30, text: "no row conditions" })); return; }
      const sorted = rs.slice().sort((a, b) => EFFECTS.indexOf(a.effect) - EFFECTS.indexOf(b.effect));
      sorted.forEach((r, i) => {
        const b = S("g", { class: "badge", transform: "translate(" + (10 + i * 15) + ",21)" });
        b.append(S("rect", { width: 13, height: 12, rx: 2.5, style: "fill:" + TK.effect(r.effect).color }), S("text", { x: 6.5, y: 9, "text-anchor": "middle", text: TK.KIND[r.kind] || "?" }));
        g.append(b);
      });
      g.append(S("text", { class: "cnt", x: 10 + rs.length * 15 + 4, y: 31, text: rs.filter((r) => r.effect === "limits_rows").length + " limit" }));
    },
  });
  document.getElementById("dag").append(graph.svg);

  /* ---- paths ---- */
  function pathsTo(t) {
    const out = [];
    const walk = (k, acc) => {
      const ups = P.upstream[k] || [];
      if (!ups.length || Ku.isSource(k)) { out.push([k, ...acc]); return; }
      for (const u of ups) walk(u, [k, ...acc]);
    };
    walk(t, []);
    return out;
  }
  const pathsEl = document.getElementById("paths");
  const sumEl = document.getElementById("sum");
  let activePath = null;

  function highlight(path) {
    const svg = graph.svg;
    const reach = new Set([sink, ...TK.upstreamClosure(sink)]);
    svg.classList.add("dimming");
    for (const [k, n] of Object.entries(graph.nodes)) {
      n.g.classList.toggle("hl", reach.has(k));
      n.g.classList.toggle("sink", k === sink);
      n.g.classList.toggle("path", !!path && path.includes(k));
    }
    const onPath = (u, v) => path && path.some((x, i) => x === u && path[i + 1] === v);
    for (const e of graph.edges) {
      e.el.classList.toggle("hl", reach.has(e.u) && reach.has(e.v));
      e.el.classList.toggle("path", !!onPath(e.u, e.v));
    }
  }

  function setSink(k) {
    sink = k;
    sinkSel.value = k;
    activePath = null;
    document.getElementById("sinkname").textContent = Ku.table(k);
    const ps = pathsTo(k).map((p) => {
      const conds = p.flatMap((x) => rowsOf(x));
      return { p, conds, lim: conds.filter((r) => r.effect === "limits_rows").length };
    });
    ps.sort((a, b) => b.conds.length - a.conds.length || b.lim - a.lim || a.p.length - b.p.length);
    const srcs = new Set(ps.map((x) => x.p[0]));
    const counts = ps.map((x) => x.conds.length);
    const own = rowsOf(k).length;
    sumEl.innerHTML = ps.length
      ? "<b>" + ps.length + "</b> paths from <b>" + srcs.size + "</b> sources. Between <b>" + Math.min(...counts) + "</b> and <b>" + Math.max(...counts) + "</b> row conditions stand on a path, " + own + " of them in " + esc(Ku.table(k)) + " itself."
      : "No paths.";
    pathsEl.replaceChildren();
    const SHOW = 14;
    const render = (n) => {
      pathsEl.replaceChildren();
      ps.slice(0, n).forEach((x) => {
        const chain = el("div", { class: "chain" });
        x.p.forEach((t, i) => {
          const n2 = rowsOf(t).length;
          const seg = el("span", { class: "seg" });
          if (i) seg.append(el("span", { class: "arr", text: "→" }));
          seg.append(i === 0 ? el("b", { text: Ku.short(t) }) : i === x.p.length - 1 ? el("b", { text: Ku.table(t) }) : el("span", { text: Ku.table(t) }));
          if (n2) seg.append(el("sup", { class: "faint", text: " " + n2 }));
          chain.append(seg, " ");
        });
        const ticks = el("div", { class: "ticks", "aria-label": x.conds.length + " conditions, " + x.lim + " limit rows" });
        x.conds.slice().sort((a, b) => EFFECTS.indexOf(a.effect) - EFFECTS.indexOf(b.effect)).forEach((r) => ticks.append(el("i", { style: "background:" + TK.effect(r.effect).color, title: KNAME[r.kind] + ": " + TK.sqlText(r.condition) })));
        ticks.append(el("span", { text: x.conds.length + " (" + x.lim + " limit)" }));
        const btn = el("button", { class: "prow", type: "button", onclick: () => { activePath = activePath === x.p ? null : x.p; for (const b of pathsEl.querySelectorAll(".prow")) b.classList.remove("on"); if (activePath) btn.classList.add("on"); highlight(activePath); },
          onmouseenter: () => highlight(x.p), onmouseleave: () => highlight(activePath), onfocus: () => highlight(x.p), onblur: () => highlight(activePath) }, chain, ticks);
        pathsEl.append(btn);
      });
      if (ps.length > n) pathsEl.append(el("button", { class: "btn", type: "button", text: "Show all " + ps.length + " paths", onclick: () => render(ps.length) }));
    };
    render(SHOW);
    highlight(null);
    renderList();
  }
  sinkSel.addEventListener("change", () => setSink(sinkSel.value));

  /* ---- grouped list ---- */
  const listEl = document.getElementById("list");
  const qEl = document.getElementById("q");
  const fbar = document.getElementById("fbar");
  const kindOn = new Set(), fxOn = new Set();
  let onlyPath = false;
  const presentKinds = [...new Set(all.map((x) => x.r.kind))];
  for (const kd of presentKinds) {
    const b = el("button", { class: "btn", type: "button", "aria-pressed": "false", text: KNAME[kd] || kd, onclick: () => { kindOn.has(kd) ? kindOn.delete(kd) : kindOn.add(kd); b.setAttribute("aria-pressed", String(kindOn.has(kd))); renderList(); } });
    fbar.append(b);
  }
  for (const e of usedFx) {
    const b = el("button", { class: "btn", type: "button", "aria-pressed": "false", onclick: () => { fxOn.has(e) ? fxOn.delete(e) : fxOn.add(e); b.setAttribute("aria-pressed", String(fxOn.has(e))); renderList(); } },
      el("span", { class: "dot", style: "border-radius:2px;margin-right:6px;background:" + TK.effect(e).color }), TK.effect(e).label);
    fbar.append(b);
  }
  const pb = el("button", { class: "btn", type: "button", "aria-pressed": "false", text: "Only upstream of the reporting table", onclick: () => { onlyPath = !onlyPath; pb.setAttribute("aria-pressed", String(onlyPath)); renderList(); } });
  fbar.append(pb);
  qEl.addEventListener("input", renderList);

  function renderList() {
    const q = qEl.value.trim().toLowerCase();
    const reach = new Set([sink, ...TK.upstreamClosure(sink)]);
    const xs = all.filter((x) => (!kindOn.size || kindOn.has(x.r.kind)) && (!fxOn.size || fxOn.has(x.r.effect)) && (!onlyPath || reach.has(x.model)) &&
      (!q || (x.r.condition + " " + x.r.columns.map((c) => Ku.short(c.table) + "." + c.column).join(" ") + " " + Ku.short(x.model)).toLowerCase().includes(q)));
    document.getElementById("lsub").textContent = xs.length + " of " + all.length + " conditions in " + new Set(xs.map((x) => x.model)).size + " models";
    listEl.replaceChildren();
    const order = models.slice().sort((a, b) => Ku.layer(a) - Ku.layer(b) || Ku.short(a).localeCompare(Ku.short(b)));
    for (const m of order) {
      const mine = xs.filter((x) => x.model === m);
      if (!mine.length) continue;
      const box = el("div", { class: "mgroup" }, el("header", {}, el("span", { class: "dot", style: "background:" + Ku.datasetColor(m) }), el("b", { text: Ku.short(m) }), el("span", { class: "tag", text: P.models[m].kind }),
        m === sink ? el("span", { class: "tag", text: "reporting table" }) : reach.has(m) ? el("span", { class: "tag", text: "upstream of " + Ku.table(sink) }) : null,
        el("span", { class: "n", text: mine.length + (mine.length === 1 ? " condition" : " conditions") })));
      for (const kd of kinds) {
        const ks = mine.filter((x) => x.r.kind === kd);
        if (!ks.length) continue;
        const kg = el("div", { class: "kgroup" }, el("h4", { text: KNAME[kd] || kd }));
        for (const { r } of ks) {
          const fx = TK.effect(r.effect);
          kg.append(el("div", { class: "frow" },
            el("span", { class: "kbadge", style: "background:" + fx.color, text: TK.KIND[r.kind] || "?" }),
            el("div", {}, el("code", { class: "sql", text: TK.sqlText(r.condition) }),
              el("div", { class: "cols", text: "columns: " + (r.columns.length ? r.columns.map((c) => Ku.short(c.table) + "." + c.column).join(", ") : "none listed") + (r.columns_complete === false ? " (marked incomplete)" : "") + (r.scope !== "main" ? " · scope: " + r.scope : "") + (r.incremental_only ? " · incremental runs only" : "") })),
            el("span", { class: "eff", title: fx.hint }, el("i", { style: "background:" + fx.color }), fx.label)));
        }
        box.append(kg);
      }
      listEl.append(box);
    }
    if (!listEl.children.length) listEl.append(el("p", { class: "empty", text: "No condition matches these filters." }));
  }

  setSink(sink);
})();
