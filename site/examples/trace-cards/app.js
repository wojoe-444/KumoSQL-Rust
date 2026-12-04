/* Example 07: trace cards. One card per column from traces.mcp (answer sentence, counts) and
 * traces.pipeline (hops, for the path diagram and the full hop list). */
(function () {
  "use strict";
  const K = window.KUMO, TR = K.traces;
  const { el, svg, esc, short } = Kumo;
  const TRANSFORMS = ["passthrough", "rename", "computed", "aggregated", "windowed", "literal", "union", "unknown"];

  // column key "<table key>.<column>" -> {table, column}
  function splitKey(full, model) {
    if (model && full.startsWith(model + ".")) return { table: model, column: full.slice(model.length + 1) };
    const i = full.lastIndexOf(".");
    return { table: full.slice(0, i), column: full.slice(i + 1) };
  }
  const nodeLabel = (t, c) => short(t) + "." + c;

  const items = Object.keys(TR.pipeline).map((key) => {
    const tr = TR.pipeline[key];
    const mcp = TR.mcp[key] || {};
    const first = tr.hops[0] || {};
    const { table, column } = splitKey(key, first.model);
    return {
      key, table, column, tr, mcp, first,
      ds: Kumo.dataset(table),
      hops: tr.hops.length,
      sources: tr.sources.length,
      filters: (mcp.counts && mcp.counts.filters) || 0,
    };
  });
  const byHops = items.slice().sort((a, b) => b.hops - a.hops || b.sources - a.sources || a.key.localeCompare(b.key));
  const SETS = {
    exec: items.filter((i) => i.ds === "executive_reporting"),
    long: byHops.slice(0, 30),
    all: items,
  };

  const state = { set: "exec", ds: null, sort: "hops", open: new Set() };

  // ---- tooltip ---------------------------------------------------------------------------
  const tip = el("div", { class: "tooltip", hidden: true });
  document.body.append(tip);
  function showTip(html, x, y) {
    tip.innerHTML = html;
    tip.hidden = false;
    const r = tip.getBoundingClientRect();
    let left = x + 12, top = y + 12;
    if (left + r.width > window.innerWidth - 8) left = Math.max(8, x - r.width - 12);
    if (top + r.height > window.innerHeight - 8) top = Math.max(8, y - r.height - 12);
    tip.style.left = left + "px";
    tip.style.top = top + "px";
  }
  const hideTip = () => { tip.hidden = true; };

  const tchip = (t) => el("span", { class: "tchip" }, el("i", { style: "background:" + Kumo.transformColor(t) }), t || "unknown");

  // ---- mini path diagram -----------------------------------------------------------------
  function mini(item) {
    const W = 360, H = 112, PAD = 14, CAP = 18;
    const hops = item.tr.hops;
    const nodes = new Map(); // id -> {t, c, depth, kind, transform}
    const edges = [];
    const id = (t, c) => t + "\u0001" + c;
    const hopById = new Map(hops.map((h) => { const s = splitKey(h.column, h.model); return [id(s.table, s.column), h]; }));
    const target = id(item.table, item.column);
    nodes.set(target, { t: item.table, c: item.column, depth: 0, kind: "tgt" });
    // longest distance from the target, walking hop sources
    const queue = [target];
    let guard = 0;
    while (queue.length && guard++ < 5000) {
      const cur = queue.shift();
      const h = hopById.get(cur);
      if (!h) continue;
      const d = nodes.get(cur).depth;
      for (const s of h.sources || []) {
        const sid = id(s.node, s.column);
        const isSrc = Kumo.isSource(s.node);
        const n = nodes.get(sid);
        if (!n) { nodes.set(sid, { t: s.node, c: s.column, depth: d + 1, kind: isSrc ? "src" : "mid" }); queue.push(sid); }
        else if (n.depth < d + 1) { n.depth = d + 1; queue.push(sid); }
      }
    }
    for (const [tid, h] of hopById) for (const s of h.sources || []) edges.push({ from: id(s.node, s.column), to: tid, transform: h.transform });
    let maxD = 0;
    for (const n of nodes.values()) if (n.kind !== "src") maxD = Math.max(maxD, n.depth);
    const srcDepth = maxD + 1;
    for (const n of nodes.values()) if (n.kind === "src") n.depth = srcDepth;
    const levels = [];
    for (const [nid, n] of nodes) (levels[n.depth] = levels[n.depth] || []).push(nid);
    const nLev = levels.length;
    const xOf = (d) => nLev === 1 ? W / 2 : PAD + 8 + ((nLev - 1 - d) / (nLev - 1)) * (W - 2 * PAD - 16);
    const pos = new Map();
    levels.forEach((ids, d) => {
      if (!ids) return;
      ids.sort((a, b) => a.localeCompare(b));
      const n = ids.length;
      const top = PAD, bot = H - CAP - PAD;
      ids.forEach((nid, i) => pos.set(nid, { x: xOf(d), y: n === 1 ? (top + bot) / 2 : top + (i * (bot - top)) / (n - 1) }));
    });
    const s = svg("svg", { class: "mini", viewBox: "0 0 " + W + " " + H, role: "img", "aria-label": "Path from " + item.sources + " source columns to " + item.column });
    for (const e of edges) {
      const a = pos.get(e.from), b = pos.get(e.to);
      if (!a || !b) continue;
      const dx = (b.x - a.x) / 2;
      s.append(svg("path", { d: "M" + a.x + "," + a.y + " C" + (a.x + dx) + "," + a.y + " " + (b.x - dx) + "," + b.y + " " + b.x + "," + b.y, stroke: Kumo.transformColor(e.transform) }));
    }
    for (const [nid, n] of nodes) {
      const p = pos.get(nid);
      const r = n.kind === "tgt" ? 5.5 : nodes.size > 24 ? 2.6 : 3.4;
      s.append(svg("circle", { class: "n " + n.kind, cx: p.x, cy: p.y, r }));
      const hit = svg("circle", { class: "hit", cx: p.x, cy: p.y, r: 8 });
      const h = hopById.get(nid);
      const html = "<code>" + esc(nodeLabel(n.t, n.c)) + "</code><div class=\"faint\" style=\"margin-top:3px\">" +
        (n.kind === "src" ? "declared source column" : h ? esc(h.transform) + (h.expression ? ": " + esc(h.expression.length > 80 ? h.expression.slice(0, 79) + "…" : h.expression) : "") : "") + "</div>";
      hit.addEventListener("mousemove", (ev) => showTip(html, ev.clientX, ev.clientY));
      hit.addEventListener("mouseleave", hideTip);
      s.append(hit);
    }
    // captions: sources on the left, models in between, the column on the right
    const capY = H - 6;
    const midModels = new Set([...nodes.values()].filter((n) => n.kind === "mid").map((n) => n.t));
    if (nLev === 1) {
      s.append(svg("text", { x: W / 2, y: capY, "text-anchor": "middle", text: "no upstream columns" }));
    } else {
      const srcN = (levels[srcDepth] || []).length;
      s.append(svg("text", { x: PAD, y: capY, text: srcN ? srcN + " source col" + (srcN === 1 ? "" : "s") : "no declared source" }));
      if (midModels.size) s.append(svg("text", { x: W / 2, y: capY, "text-anchor": "middle", text: "via " + midModels.size + " model" + (midModels.size === 1 ? "" : "s") }));
      s.append(svg("text", { x: W - PAD, y: capY, "text-anchor": "end", text: "column" }));
    }
    return s;
  }

  // ---- card ------------------------------------------------------------------------------
  function hopList(item) {
    const ol = el("ol", { class: "hops" });
    item.tr.hops.forEach((h, i) => {
      const s = splitKey(h.column, h.model);
      const body = el("div", {});
      body.append(el("div", { class: "hcol" }, el("span", {}, nodeLabel(s.table, s.column)), tchip(h.transform),
        h.status !== "traced" ? el("span", { class: "warn small" }, h.status + (h.reason ? ": " + h.reason : "")) : null));
      if (h.expression) body.append(el("pre", {}, el("code", { text: h.expression })));
      if (h.aggregation_keys && h.aggregation_keys.length) body.append(el("div", { class: "sub", html: "GROUP BY <code>" + h.aggregation_keys.map(esc).join("</code>, <code>") + "</code>" }));
      if (h.steps && h.steps.length) body.append(el("div", { class: "sub", html: "Steps: " + h.steps.map((st) => esc(st.scope) + " <code>" + esc(st.expression || st.reference || "") + "</code>").join("; ") }));
      const conds = [].concat((h.where || []).map((f) => ["where", f]), (h.join_on || []).map((f) => ["join", f]), (h.exists || []).map((f) => ["exists", f]));
      if (conds.length) {
        const ul = el("ul", { class: "conds" });
        for (const [k, f] of conds) ul.append(el("li", {}, el("span", { class: "kind" }, k), el("code", { text: f.condition }), f.effect && f.effect !== "limits_rows" ? el("span", { class: "faint" }, " (" + f.effect.replace(/_/g, " ") + ")") : null));
        body.append(el("div", { class: "sub" }, conds.length + " row condition" + (conds.length === 1 ? "" : "s") + " at this hop"), ul);
      }
      if (h.sources && h.sources.length) {
        body.append(el("div", { class: "sub" }, "From ", ...h.sources.map((x, j) => [j ? ", " : "", el("code", { text: nodeLabel(x.node, x.column) })])));
      } else body.append(el("div", { class: "sub faint" }, "No source columns."));
      ol.append(el("li", {}, el("span", { class: "num" }, String(i + 1)), body));
    });
    return ol;
  }

  function card(item) {
    const open = state.open.has(item.key);
    const outer = el("article", { class: "card" + (open ? " open" : "") });
    const c = el("div", { class: "sum" });
    outer.append(c);
    const top = el("div", { class: "top" });
    top.append(el("div", { style: "min-width:0" },
      el("div", { class: "tbl" }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(item.table) }), el("span", { class: "t", title: short(item.table) }, short(item.table))),
      el("h3", { text: item.column })));
    top.append(tchip(item.first.transform));
    c.append(top);
    if (item.mcp.answer) c.append(el("p", { class: "answer" }, item.mcp.answer));
    c.append(mini(item));
    if (item.first.expression) c.append(el("pre", { class: "expr" }, el("code", { text: item.first.expression })));
    const meta = el("div", { class: "meta" });
    if (item.first.aggregation_keys && item.first.aggregation_keys.length) meta.append(el("span", { html: "Group by <code>" + item.first.aggregation_keys.map(esc).join("</code> <code>") + "</code>" }));
    meta.append(el("span", {}, el("b", { text: String(item.filters) }), " row condition" + (item.filters === 1 ? "" : "s")));
    meta.append(el("span", {}, el("b", { text: String(item.sources) }), " source column" + (item.sources === 1 ? "" : "s")));
    if (!item.tr.complete) meta.append(el("span", { class: "warn" }, "Incomplete: " + item.tr.unknown.map((u) => Kumo.table(u.node) + "." + u.column).join(", ") + " not resolved"));
    c.append(meta);
    const btn = el("button", { class: "more", type: "button", "aria-expanded": String(open) }, open ? "Hide hops" : "Show all " + item.hops + " hop" + (item.hops === 1 ? "" : "s"));
    btn.addEventListener("click", () => {
      if (state.open.has(item.key)) state.open.delete(item.key); else state.open.add(item.key);
      const fresh = card(item);
      outer.replaceWith(fresh);
      fresh.querySelector("button.more").focus();
      if (state.open.has(item.key)) fresh.scrollIntoView({ block: "nearest" });
    });
    c.append(btn);
    if (open) outer.append(el("div", { class: "hopwrap" }, el("div", { class: "label" }, "Every hop, from the column back to its sources"), hopList(item)));
    return outer;
  }

  // ---- controls --------------------------------------------------------------------------
  const grid = document.getElementById("grid");
  const dsrow = document.getElementById("dsrow");
  const count = document.getElementById("count");
  const setBtns = [...document.querySelectorAll("[data-set]")];
  const sortSel = document.getElementById("sort");

  function sorted(list) {
    const s = list.slice();
    const byName = (a, b) => short(a.table).localeCompare(short(b.table)) || a.column.localeCompare(b.column);
    if (state.sort === "hops") s.sort((a, b) => b.hops - a.hops || b.sources - a.sources || byName(a, b));
    else if (state.sort === "sources") s.sort((a, b) => b.sources - a.sources || b.hops - a.hops || byName(a, b));
    else if (state.sort === "filters") s.sort((a, b) => b.filters - a.filters || byName(a, b));
    else s.sort(byName);
    return s;
  }
  function renderDs() {
    const base = SETS[state.set];
    const counts = new Map();
    for (const i of base) counts.set(i.ds, (counts.get(i.ds) || 0) + 1);
    if (state.ds && !counts.has(state.ds)) state.ds = null;
    const dss = Kumo.datasets().filter((d) => counts.has(d));
    const mk = (d, labelTxt, n) => {
      const b = el("button", { class: "chip", type: "button", "aria-pressed": String(state.ds === d) },
        d ? el("span", { class: "dot", style: "background:" + Kumo.datasetColor(d) }) : null, labelTxt, el("span", { class: "n" }, String(n)));
      b.addEventListener("click", () => { state.ds = d; render(); });
      return b;
    };
    dsrow.replaceChildren(mk(null, "All datasets", base.length), ...dss.map((d) => mk(d, d, counts.get(d))));
  }
  function render() {
    for (const b of setBtns) b.setAttribute("aria-pressed", String(b.dataset.set === state.set));
    renderDs();
    const list = sorted(SETS[state.set].filter((i) => !state.ds || i.ds === state.ds));
    count.textContent = list.length + " column" + (list.length === 1 ? "" : "s");
    grid.replaceChildren(...(list.length ? list.map(card) : [el("p", { class: "empty" }, "No columns match.")]));
  }
  for (const b of setBtns) b.addEventListener("click", () => {
    state.set = b.dataset.set;
    if (state.set === "long" && state.sort === "table") { state.sort = "hops"; sortSel.value = "hops"; }
    render();
  });
  sortSel.addEventListener("change", () => { state.sort = sortSel.value; render(); });

  const lg = document.getElementById("legend");
  lg.append(...TRANSFORMS.map((t) => el("span", {}, el("i", { style: "background:" + Kumo.transformColor(t) }), t)));
  const dotKey = (cls, r) => { const s = svg("svg", { width: 14, height: 14, viewBox: "0 0 14 14", class: "mini", style: "width:14px;background:none" }); s.append(svg("circle", { class: "n " + cls, cx: 7, cy: 7, r })); return s; };
  lg.append(el("span", {}, dotKey("src", 3.6), "declared source column"), el("span", {}, dotKey("mid", 3.6), "model column"), el("span", {}, dotKey("tgt", 5), "the column"));

  render();
})();
