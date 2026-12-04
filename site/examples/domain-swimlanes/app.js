/* Example 04 · Business domains: swimlanes per domain, columns per stage, cross-domain edges emphasised. */
(function () {
  "use strict";
  const P = Kumo.project;
  const LN = Kumo.data.lineage || { consumed_columns: {} };
  const el = Kumo.el, svg = Kumo.svg;

  const DOMAINS = [
    { id: "cta", name: "CTA ridership and transit", ds: ["cta", "cta_gtfs", "cta_staging", "cta_analytics"] },
    { id: "fin", name: "Finance", ds: ["finance", "finance_reporting"] },
    { id: "ops", name: "Service operations", ds: ["service_ops", "ops_reporting"] },
    { id: "org", name: "Org and people", ds: ["org", "org_reporting"] },
    { id: "exec", name: "Executive", ds: ["executive_reporting"] },
    { id: "meta", name: "Metadata, demo and assertions", ds: ["METADATA", "demo_pipelines", "dataform_assertions"] },
  ];
  const STAGES = ["Source", "Staging", "Analytics / reporting", "Assertions"];
  const domOf = (k) => {
    const d = Kumo.dataset(k);
    return DOMAINS.find((x) => x.ds.includes(d)) || DOMAINS[DOMAINS.length - 1];
  };
  const stageOf = (k) => {
    if (Kumo.isSource(k)) return 0;
    if (P.models[k].kind === "assertion") return 3;
    if (/_staging$/.test(Kumo.dataset(k))) return 1;
    return 2;
  };

  const models = Object.keys(P.models), sources = Object.keys(P.sources);
  const all = sources.concat(models);
  const ups = {}, downs = {};
  for (const k of all) { ups[k] = []; downs[k] = []; }
  const edges = [];
  for (const m of models) for (const u of P.upstream[m] || []) {
    ups[m].push(u); (downs[u] = downs[u] || []).push(m);
    edges.push({ s: u, t: m, x: domOf(u) !== domOf(m) });
  }
  const unread = new Set(sources.filter((s) => !downs[s].length));
  const consCount = (m, t) => new Set((LN.consumed_columns[m] || []).filter((c) => c.table === t).map((c) => c.column)).size;

  // ---------- state ----------
  const state = { only: "all", hideUnread: false, focus: null };
  const host = document.getElementById("lanes");
  let root, chipEls = {}, edgeEls = [], pos = {};

  const LW = 236, HEAD = 34, CH = 24, STEP = 30, LPAD = 16;
  function render() {
    host.textContent = "";
    const W = Math.max(1060, host.clientWidth);
    const SW = (W - LW) / STAGES.length, CW = Math.min(232, SW - 34);
    const visible = all.filter((k) => !(state.hideUnread && unread.has(k)));
    // cells
    const cells = {};
    for (const k of visible) { const key = domOf(k).id + "|" + stageOf(k); (cells[key] = cells[key] || []).push(k); }
    // initial order: dataset order, then topological order / name
    const dsIdx = (k) => Kumo.datasets().indexOf(Kumo.dataset(k));
    const topo = {}; (P.topological_order || []).forEach((k, i) => { topo[k] = i; });
    for (const list of Object.values(cells)) list.sort((a, b) => dsIdx(a) - dsIdx(b) || (topo[a] ?? 0) - (topo[b] ?? 0) || Kumo.table(a).localeCompare(Kumo.table(b)));
    // lane geometry
    let y = HEAD;
    const lanes = DOMAINS.map((d) => {
      const rows = Math.max(3, ...STAGES.map((_, s) => (cells[d.id + "|" + s] || []).length));
      const lane = { d, y, h: rows * STEP + LPAD * 2 + 4 };
      y += lane.h;
      return lane;
    });
    const H = y + 4;
    const laneOf = {}; lanes.forEach((l) => { laneOf[l.d.id] = l; });
    function place() {
      for (const [key, list] of Object.entries(cells)) {
        const [did, s] = key.split("|");
        const lane = laneOf[did];
        list.forEach((k, i) => { pos[k] = { x: LW + (+s) * SW + (SW - CW) / 2, y: lane.y + LPAD + i * STEP + 2, s: +s }; });
      }
    }
    place();
    // two barycenter passes inside each cell (keeps dataset groups for sources)
    const cy = (k) => pos[k].y + CH / 2;
    for (let it = 0; it < 3; it++) {
      for (const [key, list] of Object.entries(cells)) {
        const b = {};
        for (const k of list) {
          const nb = (Kumo.isSource(k) ? downs[k] : ups[k].concat(downs[k])).filter((n) => pos[n]);
          b[k] = nb.length ? nb.reduce((a, n) => a + cy(n), 0) / nb.length : 1e6 + (topo[k] ?? 0);
        }
        if (key.endsWith("|0")) list.sort((p, q) => dsIdx(p) - dsIdx(q) || b[p] - b[q]);
        else list.sort((p, q) => b[p] - b[q]);
      }
      place();
    }

    root = svg("svg", { width: W, height: H, viewBox: `0 0 ${W} ${H}`, role: "group", "aria-label": "Swimlanes by business domain" });
    root.classList.toggle("only-cross", state.only === "cross");
    // backgrounds
    lanes.forEach((l, i) => {
      root.append(svg("rect", { class: "lane-bg" + (i % 2 ? " alt" : ""), x: 0, y: l.y, width: W, height: l.h }));
      root.append(svg("line", { class: "lane-sep", x1: 0, y1: l.y, x2: W, y2: l.y }));
    });
    STAGES.forEach((s, i) => {
      root.append(svg("text", { class: "stagehead", x: LW + i * SW + (SW - CW) / 2, y: 22, text: s }));
      root.append(svg("line", { class: "stage-sep", x1: LW + i * SW, y1: HEAD - 6, x2: LW + i * SW, y2: H }));
    });
    // lane summaries
    for (const l of lanes) {
      const ms = models.filter((k) => domOf(k) === l.d), ss = sources.filter((k) => domOf(k) === l.d);
      const cols = ms.reduce((a, k) => a + (P.models[k].output_columns || []).length, 0);
      const read = ss.filter((s) => !unread.has(s)).length;
      const xin = edges.filter((e) => e.x && domOf(e.t) === l.d).length, xout = edges.filter((e) => e.x && domOf(e.s) === l.d).length;
      const g = svg("g", {});
      let ty = l.y + 26;
      g.append(svg("text", { class: "lname", x: 16, y: ty, text: l.d.name }));
      ty += 22;
      const stat = svg("text", { class: "lstat", x: 16, y: ty });
      stat.append(svg("tspan", { class: "b", text: String(ms.length) }), svg("tspan", { text: ms.length === 1 ? " model · " : " models · " }),
        svg("tspan", { class: "b", text: String(cols) }), svg("tspan", { text: " columns" }));
      g.append(stat);
      ty += 18;
      const stat2 = svg("text", { class: "lstat", x: 16, y: ty });
      stat2.append(svg("tspan", { class: "b", text: String(ss.length) }), svg("tspan", { text: ss.length === 1 ? " source" : " sources" }),
        svg("tspan", { text: ss.length ? ` (${read} read)` : "" }));
      g.append(stat2);
      ty += 18;
      g.append(svg("text", { class: "lcross", x: 16, y: ty, text: `cross-domain: ${xin} in · ${xout} out` }));
      ty += 8;
      for (const d of l.d.ds) {
        if (!all.some((k) => Kumo.dataset(k) === d)) continue;
        ty += 16;
        if (ty > l.y + l.h - 6) break;
        g.append(svg("circle", { cx: 20, cy: ty - 4, r: 4, style: `fill:${Kumo.datasetColor(d)}` }));
        g.append(svg("text", { class: "lds", x: 30, y: ty, text: d }));
      }
      root.append(g);
    }
    // edges
    const edgeG = svg("g", { "aria-hidden": "true" });
    root.append(edgeG);
    edgeEls = [];
    for (const e of edges) {
      if (!pos[e.s] || !pos[e.t]) continue;
      const a = pos[e.s], b = pos[e.t];
      let d;
      if (a.s === b.s) {
        const x = a.x + CW, y1 = a.y + CH / 2, y2 = b.y + CH / 2, bulge = 26 + Math.min(40, Math.abs(y2 - y1) * 0.15);
        d = `M${x},${y1} C${x + bulge},${y1} ${x + bulge},${y2} ${x},${y2}`;
      } else {
        const x1 = a.x + CW, y1 = a.y + CH / 2, x2 = b.x, y2 = b.y + CH / 2, dx = Math.max(30, (x2 - x1) * 0.45);
        d = `M${x1},${y1} C${x1 + dx},${y1} ${x2 - dx},${y2} ${x2},${y2}`;
      }
      const p = svg("path", { class: "e " + (e.x ? "x" : "in"), d, style: e.x ? `stroke:${Kumo.datasetColor(e.s)}` : null });
      edgeG.append(p);
      edgeEls.push({ e, p });
    }
    // chips
    chipEls = {};
    const chipG = svg("g", {});
    root.append(chipG);
    for (const k of visible) {
      const p = pos[k], src = Kumo.isSource(k);
      const xd = edges.some((e) => e.x && (e.s === k || e.t === k));
      const g = svg("g", { class: "chip-n" + (src ? " src" : "") + (unread.has(k) ? " unread" : "") + (xd ? " xd" : ""), transform: `translate(${p.x},${p.y})`, tabindex: 0,
        "aria-label": `${Kumo.short(k)}, ${src ? "source" : P.models[k].kind}, ${domOf(k).name}, reads ${ups[k].length}, read by ${downs[k].length}` });
      g.append(svg("rect", { class: "box", width: CW, height: CH, rx: 4 }));
      g.append(svg("rect", { width: 4, height: CH, rx: 1.5, style: `fill:${Kumo.datasetColor(k)}` }));
      const t = svg("text", { x: 10, y: 16, text: Kumo.table(k) });
      g.append(t);
      chipG.append(g);
      const kind = src ? "" : P.models[k].kind;
      if (kind) g.append(svg("text", { class: "k", x: CW - 6, y: 15, "text-anchor": "end", text: kind }));
      const room = CW - 16 - (kind ? 50 : 0);
      if (t.getComputedTextLength() > room) { let s = t.textContent; while (s.length > 4 && t.getComputedTextLength() > room) { s = s.slice(0, -1); t.textContent = s + "…"; } }
      chipEls[k] = g;
      const on = (ev) => { state.focus = k; paint(); showTip(k, ev, g); };
      const off = () => { state.focus = null; paint(); tip.hidden = true; };
      g.addEventListener("mouseenter", on);
      g.addEventListener("mousemove", (ev) => place2(ev.clientX + 14, ev.clientY + 14));
      g.addEventListener("mouseleave", off);
      g.addEventListener("focus", (ev) => on(null));
      g.addEventListener("blur", off);
    }
    host.classList.toggle("hide-unread", state.hideUnread);
    host.append(root);
    paint();
  }

  // ---------- tooltip ----------
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function place2(x, y) {
    const r = tip.getBoundingClientRect();
    if (x + r.width > innerWidth - 8) x = Math.max(8, x - r.width - 28);
    if (y + r.height > innerHeight - 8) y = Math.max(8, innerHeight - r.height - 8);
    tip.style.left = x + "px"; tip.style.top = y + "px";
  }
  function showTip(k, ev, g) {
    const xin = ups[k].filter((u) => domOf(u) !== domOf(k)), xout = downs[k].filter((d) => domOf(d) !== domOf(k));
    let html = `<div class="t-h">${Kumo.esc(Kumo.short(k))}</div><div class="t-s">${Kumo.esc(domOf(k).name)} · ${STAGES[stageOf(k)]}${Kumo.isSource(k) ? "" : " · " + P.models[k].kind}</div>`;
    html += `<div class="t-s">reads ${ups[k].length} (${xin.length} from other domains) · read by ${downs[k].length} (${xout.length} in other domains)</div>`;
    if (unread.has(k)) html += `<div class="t-s">Declared, but no model reads it.</div>`;
    tip.innerHTML = html; tip.hidden = false;
    if (ev) place2(ev.clientX + 14, ev.clientY + 14);
    else { const r = g.getBoundingClientRect(); place2(r.right + 8, r.top); }
  }
  function paint() {
    const f = state.focus;
    root.classList.toggle("focusing", !!f);
    const lit = new Set(f ? [f, ...ups[f], ...downs[f]] : []);
    for (const [k, g] of Object.entries(chipEls)) g.classList.toggle("lit", lit.has(k));
    for (const { e, p } of edgeEls) p.classList.toggle("lit", !!f && (e.s === f || e.t === f));
  }

  // ---------- cross-domain summary ----------
  function renderCross() {
    const xs = edges.filter((e) => e.x);
    const pairs = new Map();
    for (const e of xs) {
      const k = domOf(e.s).id + ">" + domOf(e.t).id;
      if (!pairs.has(k)) pairs.set(k, { from: domOf(e.s), to: domOf(e.t), edges: [] });
      pairs.get(k).edges.push(e);
    }
    const totalCols = xs.reduce((a, e) => a + consCount(e.t, e.s), 0);
    document.getElementById("cross-sub").textContent = `${xs.length} of ${edges.length} table reads cross a domain boundary, carrying ${totalCols} distinct consumed columns. Grouped by the domain that is read, then the domain that reads.`;
    const grid = document.getElementById("cross");
    const sorted = [...pairs.values()].sort((a, b) => DOMAINS.indexOf(a.from) - DOMAINS.indexOf(b.from) || b.edges.length - a.edges.length);
    for (const p of sorted) {
      const cols = p.edges.reduce((a, e) => a + consCount(e.t, e.s), 0);
      grid.append(el("div", { class: "pair" },
        el("h3", {}, p.from.name, el("span", { class: "arr", text: "→" }), p.to.name, el("span", { class: "n", text: `${p.edges.length} read${p.edges.length === 1 ? "" : "s"} · ${cols} columns` })),
        el("ul", {}, p.edges.sort((a, b) => Kumo.short(a.t).localeCompare(Kumo.short(b.t))).map((e) => el("li", {},
          el("span", { class: "swatch", style: `background:${Kumo.datasetColor(e.s)}` }),
          el("span", { class: "t" }, el("span", { class: "r", text: Kumo.short(e.t) }), el("span", { class: "a", text: "← " + Kumo.short(e.s) })),
          el("span", { class: "c", text: `${consCount(e.t, e.s)} col` }))))));
    }
  }

  // ---------- controls ----------
  for (const b of document.querySelectorAll("[data-edges]")) {
    b.addEventListener("click", () => {
      state.only = b.dataset.edges;
      for (const o of document.querySelectorAll("[data-edges]")) o.setAttribute("aria-checked", String(o === b));
      root.classList.toggle("only-cross", state.only === "cross");
    });
    b.addEventListener("keydown", (ev) => {
      if (ev.key !== "ArrowRight" && ev.key !== "ArrowLeft") return;
      const other = [...document.querySelectorAll("[data-edges]")].find((o) => o !== b);
      other.focus(); other.click();
    });
  }
  const ub = document.getElementById("unread");
  ub.textContent = `Hide unread sources (${unread.size})`;
  ub.addEventListener("click", () => { state.hideUnread = !state.hideUnread; ub.setAttribute("aria-pressed", String(state.hideUnread)); render(); });
  document.getElementById("status").textContent = `${edges.filter((e) => e.x).length} of ${edges.length} reads cross domains`;

  let lastW = host.clientWidth;
  window.addEventListener("resize", () => { if (Math.abs(host.clientWidth - lastW) > 40) { lastW = host.clientWidth; render(); } });
  render();
  renderCross();
})();
