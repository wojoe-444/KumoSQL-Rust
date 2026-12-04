/* Example 02 · Column flow between datasets: Sankey of column-level lineage edges. */
(function () {
  "use strict";
  const P = Kumo.project;
  const L = Kumo.data.lineage || { explain: [] };
  const el = Kumo.el, svg = Kumo.svg;

  // ---------- data: one item per (source column -> model column) ----------
  const items = [];
  let noSrc = 0;
  for (const e of L.explain) {
    const srcs = e.lineage.sources || [];
    if (!srcs.length) noSrc++;
    for (const s of srcs) items.push({ from: s, to: e.column, transform: e.lineage.transform });
  }
  document.getElementById("n-edges").textContent = items.length;
  document.getElementById("n-nosrc").textContent = noSrc;

  // dataset columns: longest path over the dataset graph (self-loops ignored)
  const dsIn = {};
  for (const it of items) {
    const a = Kumo.dataset(it.from.table), b = Kumo.dataset(it.to.table);
    if (a === b) continue;
    (dsIn[b] = dsIn[b] || new Set()).add(a);
  }
  const dsCol = {};
  function colOf(d, guard) {
    if (d in dsCol) return dsCol[d];
    if (guard.has(d)) return 0;
    guard.add(d);
    const ins = dsIn[d] ? [...dsIn[d]] : [];
    const c = ins.length ? 1 + Math.max(...ins.map((x) => colOf(x, guard))) : 0;
    dsCol[d] = c;
    return c;
  }
  const flowDs = Kumo.datasets().filter((d) => items.some((it) => Kumo.dataset(it.from.table) === d || Kumo.dataset(it.to.table) === d));
  for (const d of flowDs) colOf(d, new Set());

  // ---------- generic Sankey layout ----------
  const NODE_W = 14;
  function layout(nodes, links, W, H, o) {
    const byId = new Map(nodes.map((n) => [n.id, n]));
    for (const n of nodes) { n.ins = []; n.outs = []; }
    for (const l of links) { l.S = byId.get(l.s); l.T = byId.get(l.t); l.S.outs.push(l); l.T.ins.push(l); }
    for (const n of nodes) {
      n.inV = n.ins.reduce((a, l) => a + l.v, 0);
      n.outV = n.outs.reduce((a, l) => a + l.v, 0);
      n.v = Math.max(n.inV, n.outV, 1);
    }
    const ncol = Math.max(...nodes.map((n) => n.col)) + 1;
    const cols = [];
    for (let c = 0; c < ncol; c++) cols.push(nodes.filter((n) => n.col === c));
    const top = o.top, avail = H - o.top - o.bottom;
    const ky = Math.min(...cols.filter((c) => c.length).map((c) => (avail - (c.length - 1) * o.pad) / c.reduce((a, n) => a + n.v, 0)));
    const span = W - o.left - o.right - NODE_W;
    for (const n of nodes) { n.x = o.left + (ncol === 1 ? 0 : (n.col * span) / (ncol - 1)); n.h = Math.max(3, n.v * ky); }
    function stack(col) {
      const total = col.reduce((a, n) => a + n.h, 0) + (col.length - 1) * o.pad;
      let y = top + Math.max(0, (avail - total) / 2);
      for (const n of col) { n.y = y; y += n.h + o.pad; }
    }
    cols.forEach(stack);
    const center = (n) => n.y + n.h / 2;
    const wavg = (ls, end) => { let s = 0, w = 0; for (const l of ls) { s += center(l[end]) * l.v; w += l.v; } return w ? s / w : null; };
    for (let it = 0; it < 8; it++) {
      for (let c = 1; c < ncol; c++) {
        const b = new Map(cols[c].map((n) => [n, wavg(n.ins, "S") ?? center(n)]));
        cols[c].sort((p, q) => b.get(p) - b.get(q)); stack(cols[c]);
      }
      for (let c = ncol - 2; c >= 0; c--) {
        const b = new Map(cols[c].map((n) => [n, wavg(n.outs, "T") ?? center(n)]));
        cols[c].sort((p, q) => b.get(p) - b.get(q)); stack(cols[c]);
      }
    }
    for (const n of nodes) {
      n.outs.sort((p, q) => center(p.T) - center(q.T));
      n.ins.sort((p, q) => center(p.S) - center(q.S));
      let y = n.y + (n.h - n.outV * ky) / 2;
      for (const l of n.outs) { l.y0 = y; y += l.v * ky; }
      y = n.y + (n.h - n.inV * ky) / 2;
      for (const l of n.ins) { l.y1 = y; y += l.v * ky; }
    }
    for (const l of links) l.w = Math.max(1, l.v * ky);
    return { ncol, ky };
  }
  function ribbon(l) {
    const x0 = l.S.x + NODE_W, x1 = l.T.x, xm = (x0 + x1) / 2, a = l.y0, b = l.y1, w = l.w;
    return `M${x0},${a} C${xm},${a} ${xm},${b} ${x1},${b} L${x1},${b + w} C${xm},${b + w} ${xm},${a + w} ${x0},${a + w} Z`;
  }

  // ---------- views ----------
  const colName = (t, c) => Kumo.table(t) + "." + c;
  function overviewModel() {
    const map = new Map(), self = {};
    for (const it of items) {
      const a = Kumo.dataset(it.from.table), b = Kumo.dataset(it.to.table);
      if (a === b) { (self[a] = self[a] || []).push(it); continue; }
      const k = a + "\u0000" + b;
      if (!map.has(k)) map.set(k, { s: a, t: b, items: [] });
      map.get(k).items.push(it);
    }
    const links = [...map.values()].map((l) => ({ ...l, v: l.items.length }));
    const nodes = flowDs.map((d) => ({ id: d, col: dsCol[d], label: d, color: Kumo.datasetColor(d), self: self[d] || [], ds: d }));
    return { nodes, links };
  }
  function drillModel(D) {
    const map = new Map(), touched = new Set();
    for (const it of items) {
      const a = it.from.table, b = it.to.table;
      if (Kumo.dataset(a) !== D && Kumo.dataset(b) !== D) continue;
      const k = a + "\u0000" + b;
      if (!map.has(k)) map.set(k, { s: a, t: b, items: [] });
      map.get(k).items.push(it);
      touched.add(a); touched.add(b);
    }
    const links = [...map.values()].map((l) => ({ ...l, v: l.items.length }));
    const inner = [...touched].filter((t) => Kumo.dataset(t) === D);
    const ins = {};
    for (const l of links) (ins[l.t] = ins[l.t] || []).push(l.s);
    const depth = {};
    const dep = (t, g = new Set()) => {
      if (t in depth) return depth[t];
      if (g.has(t)) return 0; g.add(t);
      const p = (ins[t] || []).filter((s) => Kumo.dataset(s) === D || Kumo.dataset(t) === D);
      return (depth[t] = p.length ? 1 + Math.max(...p.map((s) => dep(s, g))) : 0);
    };
    // upstream externals: column 0; inner tables by depth; downstream externals after the deepest inner table
    const upExt = [...touched].filter((t) => Kumo.dataset(t) !== D && links.some((l) => l.s === t));
    const downExt = [...touched].filter((t) => Kumo.dataset(t) !== D && !upExt.includes(t));
    const col = {};
    for (const t of upExt) col[t] = 0;
    for (const t of inner) col[t] = dep(t);
    // compress inner columns so they start right after the externals
    const innerCols = [...new Set(inner.map((t) => col[t]))].sort((a, b) => a - b);
    const base = upExt.length ? 1 : 0;
    for (const t of inner) col[t] = base + innerCols.indexOf(col[t]);
    const lastInner = Math.max(...inner.map((t) => col[t]));
    for (const t of downExt) col[t] = lastInner + 1;
    const order = Kumo.datasets();
    const sortKey = (t) => order.indexOf(Kumo.dataset(t)) * 1000 + (P.topological_order || []).indexOf(t);
    const nodes = [...touched].sort((a, b) => sortKey(a) - sortKey(b)).map((t) => ({
      id: t, col: col[t], label: Kumo.short(t), color: Kumo.datasetColor(t), ds: Kumo.dataset(t), inner: Kumo.dataset(t) === D,
    }));
    return { nodes, links };
  }

  // ---------- tooltip ----------
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function place(x, y) {
    const r = tip.getBoundingClientRect();
    if (x + r.width > innerWidth - 8) x = Math.max(8, x - r.width - 28);
    if (y + r.height > innerHeight - 8) y = Math.max(8, innerHeight - r.height - 8);
    tip.style.left = x + "px"; tip.style.top = y + "px";
  }
  function showTip(html, ev, anchor) {
    tip.innerHTML = html; tip.hidden = false;
    if (ev) place(ev.clientX + 14, ev.clientY + 14);
    else if (anchor) { const r = anchor.getBoundingClientRect(); place(r.left + r.width / 2, r.top + r.height / 2); }
  }
  const hideTip = () => { tip.hidden = true; };
  const linkTitle = (l) => (state.drill ? `${Kumo.short(l.s)} → ${Kumo.short(l.t)}` : `${l.s} → ${l.t}`);
  function linkTip(l) {
    const max = 12;
    const lis = l.items.slice(0, max).map((it) => `<li>${Kumo.esc(colName(it.to.table, it.to.column))} <span class="a">← ${Kumo.esc(colName(it.from.table, it.from.column))}</span></li>`).join("");
    return `<div class="t-h">${Kumo.esc(linkTitle(l))}</div><div class="t-s">${l.v} column edge${l.v === 1 ? "" : "s"} · model column ← source column</div><ul>${lis}</ul>` +
      (l.items.length > max ? `<div class="more">and ${l.items.length - max} more · click to list all below</div>` : `<div class="more">Click to pin the list below</div>`);
  }

  // ---------- render ----------
  const chart = document.getElementById("chart");
  const detail = document.getElementById("detail");
  const state = { drill: null, pinned: null };
  let current = null;

  function render() {
    hideTip();
    chart.textContent = "";
    const m = state.drill ? drillModel(state.drill) : overviewModel();
    const W = Math.max(chart.clientWidth - 16, state.drill ? 1000 : 900);
    const perCol = {};
    for (const n of m.nodes) perCol[n.col] = (perCol[n.col] || 0) + 1;
    const maxPer = Math.max(...Object.values(perCol));
    const H = state.drill ? Math.max(480, maxPer * 44 + 70) : 560;
    const lastCol = Math.max(...m.nodes.map((n) => n.col));
    const labelW = state.drill ? 250 : 150;
    layout(m.nodes, m.links, W, H, { top: state.drill ? 16 : 32, bottom: 16, left: 4, right: labelW + 8, pad: state.drill ? 18 : 26 });
    // last column labels go left; push that column's nodes to the right edge
    for (const n of m.nodes) if (n.col === lastCol) n.x = W - NODE_W - 4;
    current = m;
    const root = svg("svg", { width: W, height: H, viewBox: `0 0 ${W} ${H}`, role: "group", "aria-label": state.drill ? `Column flow for ${state.drill}, by table` : "Column flow between datasets" });
    if (!state.drill) {
      const xs = {};
      for (const n of m.nodes) xs[n.col] = n.x;
      for (const c of Object.keys(xs)) {
        const x = xs[c], last = +c === lastCol;
        root.append(svg("text", { class: "colhead", x: last ? x + NODE_W : x, y: 14, "text-anchor": last ? "end" : "start", text: +c === 0 ? "Sources" : `Step ${c}` }));
      }
    }
    const linkG = svg("g", {}), nodeG = svg("g", {});
    root.append(linkG, nodeG);
    const pinKey = state.pinned;
    for (const l of m.links.sort((a, b) => b.v - a.v)) {
      const key = l.s + "\u0000" + l.t;
      const p = svg("path", {
        class: "link" + (pinKey === key ? " pinned" : ""), d: ribbon(l), style: `fill:${l.S.color}`, tabindex: 0, role: "button",
        "aria-label": `${linkTitle(l)}: ${l.v} column edges`, "aria-pressed": pinKey === key ? "true" : "false",
      });
      l.el = p;
      p.addEventListener("mouseenter", (ev) => showTip(linkTip(l), ev));
      p.addEventListener("mousemove", (ev) => place(ev.clientX + 14, ev.clientY + 14));
      p.addEventListener("mouseleave", hideTip);
      p.addEventListener("focus", () => showTip(linkTip(l), null, p));
      p.addEventListener("blur", hideTip);
      const pin = () => { state.pinned = key; render(); renderDetail(); };
      p.addEventListener("click", pin);
      p.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); pin(); } });
      linkG.append(p);
    }
    for (const n of m.nodes) {
      const canDrill = !state.drill || !n.inner;
      const g = svg("g", { class: "node" + (canDrill ? "" : " static"), tabindex: 0, role: canDrill ? "button" : "img",
        "aria-label": `${n.label}: ${n.inV} column edges in, ${n.outV} out${canDrill ? (state.drill ? ". Press to open its dataset" : ". Press to open") : ""}` });
      g.append(svg("rect", { x: n.x, y: n.y, width: NODE_W, height: n.h, rx: 2, style: `fill:${n.color}` }));
      const left = n.col === lastCol;
      const tx = left ? n.x - 6 : n.x + NODE_W + 6, ty = n.y + n.h / 2 + 4;
      const t = svg("text", { x: tx, y: ty, "text-anchor": left ? "end" : "start" });
      t.append(svg("tspan", { text: n.label + " " }), svg("tspan", { class: "n", text: String(Math.max(n.inV, n.outV)) }));
      g.append(t);
      if (n.self && n.self.length) g.append(svg("text", { class: "self", x: tx, y: ty + 15, "text-anchor": left ? "end" : "start", text: `+${n.self.length} within ${n.label}` }));
      const hl = (on) => {
        root.classList.toggle("dim", on);
        for (const l of n.ins.concat(n.outs)) l.el.classList.toggle("hot", on);
      };
      const nodeTip = () => `<div class="t-h">${Kumo.esc(n.label)}</div><div class="t-s">${n.inV} column edges in · ${n.outV} out${n.self && n.self.length ? ` · ${n.self.length} within the dataset` : ""}</div>` +
        (canDrill ? `<div class="more">${state.drill ? "Click to open " + Kumo.esc(n.ds) : "Click to see its tables"}</div>` : "");
      g.addEventListener("mouseenter", (ev) => { hl(true); showTip(nodeTip(), ev); });
      g.addEventListener("mousemove", (ev) => place(ev.clientX + 14, ev.clientY + 14));
      g.addEventListener("mouseleave", () => { hl(false); hideTip(); });
      g.addEventListener("focus", () => { hl(true); showTip(nodeTip(), null, g); });
      g.addEventListener("blur", () => { hl(false); hideTip(); });
      if (canDrill) {
        g.addEventListener("click", () => drill(n.ds));
        g.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); drill(n.ds); } });
      }
      nodeG.append(g);
    }
    chart.append(root);
    renderCrumbs();
    document.getElementById("hint").textContent = state.drill
      ? `Tables in ${state.drill} in the middle, the tables feeding them on the left, the tables reading them on the right. Click an outside table to open its dataset.`
      : "Band width = number of column-level lineage edges. Hover a band to list its columns; click a dataset to open it.";
  }
  function renderCrumbs() {
    const c = document.getElementById("crumbs");
    c.textContent = "";
    if (state.drill) {
      const b = el("button", { type: "button", text: "All datasets" });
      b.addEventListener("click", () => drill(null));
      c.append(b, el("span", { class: "sep", text: "/" }), el("span", { class: "here", text: state.drill }));
    } else c.append(el("span", { class: "here", text: "All datasets" }));
    document.getElementById("drill").value = state.drill || "";
  }

  // ---------- detail ----------
  function renderDetail() {
    detail.textContent = "";
    const l = current && current.links.find((x) => x.s + "\u0000" + x.t === state.pinned);
    if (!l) {
      detail.append(el("p", { class: "label", text: "Columns" }), el("h2", { text: "No band selected" }), el("p", { class: "sub", text: "Click a band to list the column edges it carries." }));
      return;
    }
    const byTarget = new Map();
    for (const it of l.items) { if (!byTarget.has(it.to.table)) byTarget.set(it.to.table, []); byTarget.get(it.to.table).push(it); }
    const srcTables = new Set(l.items.map((it) => it.from.table));
    detail.append(el("p", { class: "label", text: "Columns in this band" }), el("h2", { class: "mono", text: linkTitle(l) }),
      el("p", { class: "sub", text: `${l.v} column edge${l.v === 1 ? "" : "s"}: ${srcTables.size} source table${srcTables.size === 1 ? "" : "s"} feeding ${byTarget.size} model table${byTarget.size === 1 ? "" : "s"}. Each row is a model column and the upstream column it is computed from.` }));
    const tfs = [...new Set(l.items.map((it) => it.transform))];
    detail.append(el("div", { class: "legend" }, tfs.map((t) => el("span", {}, el("span", { class: "tfdot", style: `background:${Kumo.transformColor(t)}` }), t))));
    const groups = el("div", { class: "groups" });
    for (const [t, its] of byTarget) {
      groups.append(el("div", { class: its.length > 14 ? "group big" : "group" },
        el("h3", {}, el("span", { class: "dot", style: `background:${Kumo.datasetColor(t)}` }), Kumo.short(t), el("span", { class: "n", text: `· ${its.length}` })),
        el("table", {}, its.map((it) => el("tr", {},
          el("td", { class: "mc", text: it.to.column }), el("td", { class: "arrow", text: "←" }),
          el("td", { class: "src", text: Kumo.short(it.from.table) + "." + it.from.column }),
          el("td", { class: "tf" }, el("span", { class: "tfdot", style: `background:${Kumo.transformColor(it.transform)}` }), it.transform))))));
    }
    detail.append(groups);
  }

  function drill(d) {
    state.drill = d;
    try { history.replaceState(null, "", d ? "#ds=" + encodeURIComponent(d) : location.pathname + location.search); } catch (e) { /* file: or sandboxed */ }
    const m = d ? drillModel(d) : overviewModel();
    const big = m.links.slice().sort((a, b) => b.v - a.v)[0];
    state.pinned = d ? (big ? big.s + "\u0000" + big.t : null) : "finance_reporting\u0000executive_reporting";
    render(); renderDetail();
  }

  const sel = document.getElementById("drill");
  sel.append(el("option", { value: "", text: "All datasets" }));
  for (const d of flowDs) sel.append(el("option", { value: d, text: d }));
  sel.addEventListener("change", () => drill(sel.value || null));

  let lastW = 0;
  window.addEventListener("resize", () => {
    const w = chart.clientWidth;
    if (Math.abs(w - lastW) > 40) { lastW = w; render(); }
  });
  lastW = chart.clientWidth;
  const fromHash = decodeURIComponent((location.hash.match(/ds=([^&]+)/) || [])[1] || "");
  drill(flowDs.includes(fromHash) ? fromHash : null);
})();
