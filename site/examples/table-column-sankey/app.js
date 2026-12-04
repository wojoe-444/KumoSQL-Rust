/* Example 08: column Sankey for one table. Merges traces.pipeline hops of every output column
 * into one graph; link widths are an equal split of each output column (illustrative). */
(function () {
  "use strict";
  const K = window.KUMO, P = K.project, TR = K.traces;
  const { el, svg, esc, short } = Kumo;
  const SEP = "\u0001";
  const id = (t, c) => t + SEP + c;
  const split = (k) => { const i = k.indexOf(SEP); return [k.slice(0, i), k.slice(i + 1)]; };
  const label = (k) => { const [t, c] = split(k); return short(t) + "." + c; };
  const TRANSFORMS = ["passthrough", "rename", "computed", "aggregated", "windowed", "literal", "union", "unknown"];
  const fmt = (v) => (Math.round(v * 100) / 100).toString();

  // ---- build the merged graph --------------------------------------------------------------
  function build(T) {
    const m = P.models[T];
    const outs = (m.output_columns || []).filter((c) => TR.pipeline[T + "." + c]);
    const hopOf = new Map();
    for (const c of outs) for (const h of TR.pipeline[T + "." + c].hops) hopOf.set(id(h.model, h.column.slice(h.model.length + 1)), h);
    const nodes = new Map();
    const node = (k) => {
      if (!nodes.has(k)) { const [t, c] = split(k); nodes.set(k, { key: k, t, c, value: 0, ins: [], outs: [], hop: hopOf.get(k) || null, terminal: 0 }); }
      return nodes.get(k);
    };
    for (const c of outs) { const n = node(id(T, c)); n.value = 1; n.isOut = true; }
    // reachable set
    const stack = outs.map((c) => id(T, c));
    while (stack.length) {
      const k = stack.pop();
      const h = hopOf.get(k);
      for (const s of (h && h.sources) || []) { const sk = id(s.node, s.column); if (!nodes.has(sk)) { node(sk); stack.push(sk); } }
    }
    // propagate the equal split, deepest tables first
    const order = [...nodes.values()].sort((a, b) => Kumo.layer(b.t) - Kumo.layer(a.t));
    const links = new Map();
    for (const n of order) {
      const h = n.hop;
      const srcs = [...new Set(((h && h.sources) || []).map((s) => id(s.node, s.column)))];
      if (!srcs.length) { if (!Kumo.isSource(n.t)) n.terminal = n.value; continue; }
      const share = n.value / srcs.length;
      for (const sk of srcs) {
        const lk = sk + ">" + n.key;
        if (!links.has(lk)) { const l = { from: sk, to: n.key, value: 0, hop: h }; links.set(lk, l); nodes.get(sk).outs.push(l); n.ins.push(l); }
        links.get(lk).value += share;
        nodes.get(sk).value += share;
      }
    }
    return { T, outs, nodes, links: [...links.values()] };
  }

  // ---- layout ------------------------------------------------------------------------------
  const KPX = 30, NW = 10, SLOT = 17, GAP = 4, GHEAD = 20, GGAP = 14, TOP = 38, PADL = 16;
  let RIGHT = 250; // room for the output labels, set per table
  function layout(g, availW) {
    const layerVals = [...new Set([...g.nodes.values()].map((n) => Kumo.layer(n.t)))].sort((a, b) => a - b);
    const cols = layerVals.map((lv) => ({ lv, groups: [] }));
    const groups = new Map();
    for (const n of g.nodes.values()) {
      if (!groups.has(n.t)) { const gr = { t: n.t, nodes: [], li: layerVals.indexOf(Kumo.layer(n.t)) }; groups.set(n.t, gr); cols[gr.li].groups.push(gr); }
      groups.get(n.t).nodes.push(n);
    }
    const outOrder = new Map(g.outs.map((c, i) => [c, i]));
    for (const gr of groups.values()) gr.nodes.sort((a, b) => (outOrder.has(a.c) && outOrder.has(b.c) && gr.t === g.T ? outOrder.get(a.c) - outOrder.get(b.c) : a.c.localeCompare(b.c)));
    for (const c of cols) c.groups.sort((a, b) => short(a.t).localeCompare(short(b.t)));
    const nl = cols.length;
    const lastHead = short(g.T) + "  · " + P.models[g.T].kind;
    RIGHT = Math.max(200, Math.ceil(Math.max(lastHead.length * 6.4, ...g.outs.map((c) => c.length * 7.3 + 16))) + 16);
    const sp = nl > 1 ? Math.max(250, Math.floor((availW - PADL - RIGHT - NW) / (nl - 1))) : 0;
    const hOf = (n) => Math.max(2, n.value * KPX);
    let maxH = 0;
    function place() {
      maxH = 0;
      for (const c of cols) {
        c.h = c.groups.reduce((s, gr) => s + GHEAD + gr.nodes.reduce((a, n) => a + Math.max(hOf(n), SLOT) + GAP, 0), 0) + GGAP * Math.max(0, c.groups.length - 1);
        maxH = Math.max(maxH, c.h);
      }
      cols.forEach((c, i) => {
        let y = TOP + (maxH - c.h) / 2;
        const x = PADL + i * sp;
        for (const gr of c.groups) {
          gr.x = x; gr.y = y;
          y += GHEAD;
          for (const n of gr.nodes) {
            const slot = Math.max(hOf(n), SLOT);
            n.x = x; n.h = hOf(n); n.y = y + (slot - n.h) / 2; n.cy = y + slot / 2;
            y += slot + GAP;
          }
          y += GGAP;
        }
      });
    }
    const bary = (n) => {
      let s = 0, w = 0;
      for (const l of n.ins) { s += g.nodes.get(l.from).cy * l.value; w += l.value; }
      for (const l of n.outs) { s += g.nodes.get(l.to).cy * l.value; w += l.value; }
      return w ? s / w : n.cy;
    };
    place();
    for (let it = 0; it < 8; it++) {
      for (const c of cols) {
        for (const gr of c.groups) {
          if (gr.t !== g.T || it > 3) {
            const b = new Map(gr.nodes.map((n) => [n, bary(n)]));
            gr.nodes.sort((a, z) => b.get(a) - b.get(z));
          }
          gr.b = gr.nodes.reduce((s, n) => s + bary(n), 0) / gr.nodes.length;
        }
        c.groups.sort((a, z) => a.b - z.b);
      }
      place();
    }
    // link end offsets, stacked by the other end's position
    for (const n of g.nodes.values()) {
      let o = 0;
      for (const l of n.outs.slice().sort((a, b) => g.nodes.get(a.to).cy - g.nodes.get(b.to).cy)) { const w = l.value * KPX; l.y0 = n.y + o + w / 2; o += w; }
      o = 0;
      for (const l of n.ins.slice().sort((a, b) => g.nodes.get(a.from).cy - g.nodes.get(b.from).cy)) { const w = l.value * KPX; l.y1 = n.y + o + w / 2; o += w; }
    }
    const width = PADL + (nl - 1) * sp + NW + RIGHT;
    return { cols, groups, sp, width, height: TOP + maxH + 16 };
  }

  // ---- tooltip -----------------------------------------------------------------------------
  const tip = el("div", { class: "tooltip", hidden: true });
  document.body.append(tip);
  function showTip(html, x, y) {
    tip.innerHTML = html; tip.hidden = false;
    const r = tip.getBoundingClientRect();
    let left = x + 14, top = y + 14;
    if (left + r.width > window.innerWidth - 8) left = Math.max(8, x - r.width - 14);
    if (top + r.height > window.innerHeight - 8) top = Math.max(8, y - r.height - 14);
    tip.style.left = left + "px"; tip.style.top = top + "px";
  }
  const hideTip = () => { tip.hidden = true; };
  const tchipH = (t) => '<span class="tchip"><i style="background:' + Kumo.transformColor(t) + '"></i>' + esc(t || "unknown") + "</span>";
  function hopHtml(h) {
    if (!h) return '<div class="r">Declared source column.</div>';
    let s = '<div class="r">' + tchipH(h.transform) + (h.status !== "traced" ? ' <span style="color:var(--t-unk)">' + esc(h.status) + (h.reason ? ": " + esc(h.reason) : "") + "</span>" : "") + "</div>";
    if (h.expression) s += "<pre>" + esc(h.expression) + "</pre>";
    if (h.aggregation_keys && h.aggregation_keys.length) s += '<div class="r">GROUP BY <code>' + h.aggregation_keys.map(esc).join("</code>, <code>") + "</code></div>";
    if (h.steps && h.steps.length) s += '<div class="r">' + h.steps.map((st) => esc(st.scope) + ": <code>" + esc(st.expression || st.reference || "") + "</code>").join("<br>") + "</div>";
    return s;
  }

  // ---- render ------------------------------------------------------------------------------
  const svgEl = document.getElementById("sankey");
  const scroller = svgEl.parentElement;
  const sel = document.getElementById("tbl");

  function render(T) {
    const g = build(T);
    const lay = layout(g, scroller.clientWidth);
    svgEl.replaceChildren();
    svgEl.setAttribute("width", lay.width);
    svgEl.setAttribute("height", lay.height);
    svgEl.setAttribute("viewBox", "0 0 " + lay.width + " " + lay.height);
    svgEl.setAttribute("aria-label", "Sankey of " + short(T) + ": " + g.outs.length + " output columns from " + [...g.nodes.values()].filter((n) => Kumo.isSource(n.t)).length + " source columns");
    const nOut = g.outs.length;

    lay.cols.forEach((c, i) => {
      const x = PADL + i * lay.sp;
      const txt = i === lay.cols.length - 1 ? "Output columns" : c.groups.every((gr) => Kumo.isSource(gr.t)) ? "Declared sources" : "Model columns · depth " + c.lv;
      svgEl.append(svg("text", { class: "colhead", x, y: 18, text: txt }));
    });

    const linkG = svg("g", {});
    const nodeG = svg("g", {});
    svgEl.append(linkG, nodeG);
    const linkEls = [];
    for (const l of g.links) {
      const a = g.nodes.get(l.from), b = g.nodes.get(l.to);
      const x0 = a.x + NW, x1 = b.x, dx = (x1 - x0) / 2;
      const p = svg("path", {
        class: "link", d: "M" + x0 + "," + l.y0 + " C" + (x0 + dx) + "," + l.y0 + " " + (x1 - dx) + "," + l.y1 + " " + x1 + "," + l.y1,
        stroke: Kumo.transformColor(l.hop && l.hop.transform), "stroke-width": Math.max(1, l.value * KPX),
      });
      const html = "<code>" + esc(label(l.from)) + "</code> → <code>" + esc(label(l.to)) + "</code>" + hopHtml(l.hop) +
        '<div class="r faint">Carries ' + fmt(l.value) + " of the table's " + nOut + " output columns</div>";
      p.addEventListener("mousemove", (ev) => showTip(html, ev.clientX, ev.clientY));
      p.addEventListener("mouseleave", hideTip);
      linkG.append(p);
      linkEls.push({ l, p });
    }

    for (const gr of lay.groups.values()) {
      const head = svg("g", {});
      head.append(svg("rect", { x: gr.x, y: gr.y + 4, width: 3, height: 11, rx: 1, fill: Kumo.datasetColor(gr.t) }));
      const txt = svg("text", { class: "gh", x: gr.x + 8, y: gr.y + 13, text: short(gr.t) + (Kumo.isSource(gr.t) ? "" : P.models[gr.t] ? "  · " + P.models[gr.t].kind : "") });
      head.append(txt);
      nodeG.append(head);
    }

    const ndEls = new Map();
    for (const n of g.nodes.values()) {
      const nd = svg("g", { class: "nd", tabindex: 0, role: "button", "aria-label": label(n.key) });
      nd.append(svg("rect", { class: "node", x: n.x, y: n.y, width: NW, height: n.h, rx: 1.5, fill: Kumo.datasetColor(n.t) }));
      nd.append(svg("text", { class: "nl" + (n.isOut ? " out" : ""), x: n.x + NW + 6, y: n.cy + 4, text: n.c }));
      if (n.terminal > 0) nd.append(svg("text", { class: "stub", x: n.x - 6, y: n.cy + 4, "text-anchor": "end", text: n.hop && n.hop.status === "unknown" ? "not resolved" : "no upstream" }));
      const html = () => "<code>" + esc(label(n.key)) + "</code>" + hopHtml(n.hop) +
        '<div class="r faint">' + (n.isOut ? "Output column" : "Feeds " + fmt(n.value) + " of the table's " + nOut + " output columns") + "</div>";
      const on = (ev) => { focusOn(n.key); if (ev && ev.clientX != null) showTip(html(), ev.clientX, ev.clientY); };
      nd.addEventListener("mouseenter", on);
      nd.addEventListener("mousemove", (ev) => showTip(html(), ev.clientX, ev.clientY));
      nd.addEventListener("mouseleave", () => { unfocus(); hideTip(); });
      nd.addEventListener("focus", () => { focusOn(n.key); const r = nd.getBoundingClientRect(); showTip(html(), r.right, r.bottom); });
      nd.addEventListener("blur", () => { unfocus(); hideTip(); });
      nodeG.append(nd);
      ndEls.set(n.key, nd);
    }

    function focusOn(k) {
      const set = new Set([k]);
      const up = [k], dn = [k];
      while (up.length) for (const l of g.nodes.get(up.pop()).ins) if (!set.has(l.from)) { set.add(l.from); up.push(l.from); }
      const dset = new Set([k]);
      while (dn.length) for (const l of g.nodes.get(dn.pop()).outs) if (!dset.has(l.to)) { dset.add(l.to); dn.push(l.to); }
      for (const v of dset) set.add(v);
      svgEl.classList.add("focus");
      for (const [key, e] of ndEls) e.classList.toggle("dim", !set.has(key));
      for (const { l, p } of linkEls) p.classList.toggle("hot", set.has(l.from) && set.has(l.to));
    }
    function unfocus() {
      svgEl.classList.remove("focus");
      for (const e of ndEls.values()) e.classList.remove("dim");
      for (const { p } of linkEls) p.classList.remove("hot");
    }

    renderLegends(g);
    renderSummary(g);
    renderBars(g);
    renderOuts(g);
  }

  function renderLegends(g) {
    const present = new Set(g.links.map((l) => (l.hop && l.hop.transform) || "unknown"));
    const lt = document.getElementById("legend-t");
    lt.replaceChildren(el("span", { class: "lt" }, "Ribbon: transform"), ...TRANSFORMS.filter((t) => present.has(t)).map((t) => el("span", {}, el("i", { class: "l", style: "background:" + Kumo.transformColor(t) }), t)));
    const ds = Kumo.datasets().filter((d) => [...g.nodes.values()].some((n) => Kumo.dataset(n.t) === d));
    document.getElementById("legend-d").replaceChildren(el("span", { class: "lt" }, "Node: dataset"), ...ds.map((d) => el("span", {}, el("i", { class: "n", style: "background:" + Kumo.datasetColor(d) }), d)));
  }

  function renderSummary(g) {
    const ns = [...g.nodes.values()];
    const src = ns.filter((n) => Kumo.isSource(n.t));
    const mid = ns.filter((n) => !Kumo.isSource(n.t) && n.t !== g.T);
    const stat = (v, s) => el("div", { class: "stat" }, el("b", { text: String(v) }), el("span", { text: s }));
    document.getElementById("summary").replaceChildren(
      stat(g.outs.length, "output columns"),
      stat(mid.length, "intermediate model columns"),
      stat(new Set(mid.map((n) => n.t)).size, "intermediate models"),
      stat(src.length, "source columns"),
      stat(new Set(src.map((n) => n.t)).size, "source tables"));
  }

  function renderBars(g) {
    const by = new Map();
    let ended = 0;
    for (const n of g.nodes.values()) {
      if (Kumo.isSource(n.t)) by.set(n.t, (by.get(n.t) || 0) + n.value);
      ended += n.terminal;
    }
    const rows = [...by.entries()].sort((a, b) => b[1] - a[1]);
    const total = g.outs.length;
    const max = Math.max(ended, ...rows.map((r) => r[1]), 0.0001);
    const li = (nameEl, v, color) => el("li", {}, nameEl,
      el("div", { class: "track" }, el("div", { class: "fill", style: "width:" + (100 * v / max).toFixed(1) + "%;" + (color ? "background:" + color : "") })),
      el("span", { class: "v" }, Math.round(100 * v / total) + "%"));
    const list = rows.map(([t, v]) => li(el("span", { class: "nm" }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(t) }), el("span", { title: short(t) }, short(t))), v, Kumo.datasetColor(t)));
    if (ended > 0.0001) list.push(li(el("span", { class: "nm" }, el("span", { class: "dot", style: "background:var(--ink-3)" }), el("span", {}, "no upstream (literal) or not resolved")), ended, "var(--ink-3)"));
    document.getElementById("bars").replaceChildren(...list);
  }

  function renderOuts(g) {
    const t = document.getElementById("outs");
    t.replaceChildren(el("thead", {}, el("tr", {}, el("th", {}, "Column"), el("th", {}, "Transform"), el("th", { class: "num" }, "Sources"), el("th", {}, "Expression"))));
    const tb = el("tbody", {});
    for (const c of g.outs) {
      const tr = TR.pipeline[g.T + "." + c];
      const h = tr.hops[0] || {};
      tb.append(el("tr", {},
        el("td", {}, el("code", { text: c })),
        el("td", { html: tchipH(h.transform) }),
        el("td", { class: "num" }, String(tr.sources.length)),
        el("td", {}, h.expression && h.expression !== c ? el("code", { text: h.expression.length > 120 ? h.expression.slice(0, 119) + "…" : h.expression }) : el("span", { class: "faint" }, "same name"))));
    }
    t.append(tb);
  }

  // ---- picker ------------------------------------------------------------------------------
  const models = Object.keys(P.models);
  for (const d of Kumo.datasets()) {
    const ms = models.filter((m) => Kumo.dataset(m) === d).sort();
    if (!ms.length) continue;
    const og = el("optgroup", { label: d });
    for (const m of ms) og.append(el("option", { value: m }, short(m) + " (" + (P.models[m].output_columns || []).length + " columns)"));
    sel.append(og);
  }
  const DEFAULT = models.find((m) => short(m) === "executive_reporting.route_cost_efficiency") || models[0];
  const fromHash = () => { const h = decodeURIComponent(location.hash.slice(1)); return models.find((m) => short(m) === h); };
  function go(T, push) {
    sel.value = T;
    hideTip();
    render(T);
    if (push) { try { history.replaceState(null, "", "#" + short(T)); } catch (e) { /* file: */ } }
  }
  sel.addEventListener("change", () => go(sel.value, true));
  window.addEventListener("hashchange", () => { const T = fromHash(); if (T) go(T, false); });
  let rt;
  window.addEventListener("resize", () => { clearTimeout(rt); rt = setTimeout(() => render(sel.value), 150); });
  go(fromHash() || DEFAULT, false);
})();
