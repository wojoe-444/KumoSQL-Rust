/* Example 01 · Pipeline map: layered DAG of every model and source. */
(function () {
  "use strict";
  const P = Kumo.project;
  const D = (Kumo.data.tables && Kumo.data.tables.describe) || {};
  const el = Kumo.el, svg = Kumo.svg;

  const models = Object.keys(P.models);
  const sources = Object.keys(P.sources);
  const all = sources.concat(models);
  const ups = {}, downs = {};
  for (const k of all) { ups[k] = []; downs[k] = []; }
  const edges = [];
  for (const m of models) for (const u of P.upstream[m] || []) {
    if (!(u in ups)) { ups[u] = []; downs[u] = []; }
    ups[m].push(u); downs[u].push(m); edges.push({ s: u, t: m });
  }
  const kindOf = (k) => (Kumo.isSource(k) ? "source" : P.models[k].kind);
  const unread = new Set(sources.filter((s) => downs[s].length === 0));
  const layerOf = {};
  for (const k of all) layerOf[k] = Kumo.layer(k);
  const maxLayer = Math.max(...Object.values(layerOf));

  // closures
  function closure(k, next) {
    const seen = new Set(), stack = [k];
    while (stack.length) for (const n of next[stack.pop()] || []) if (!seen.has(n)) { seen.add(n); stack.push(n); }
    return seen;
  }
  const upAll = {}, downAll = {};
  for (const k of all) { upAll[k] = closure(k, ups); downAll[k] = closure(k, downs); }

  // ---------- layout ----------
  const NW = 168, GAP = 38, PITCH = NW + GAP, PADX = 8, TOP = 34;
  const SRC_H = 22, SRC_STEP = 26, GROUP_HEAD = 22, GROUP_GAP = 8;
  const MOD_H = 34, MOD_STEP = 44;
  const xOf = (k) => PADX + layerOf[k] * PITCH;

  const layers = [];
  for (let i = 0; i <= maxLayer; i++) layers.push([]);
  for (const k of P.topological_order || models) if (P.models[k]) layers[layerOf[k]].push(k);
  for (const k of models) if (!layers[layerOf[k]].includes(k)) layers[layerOf[k]].push(k);

  // layer 0: read sources grouped by dataset, then the unread group
  const readDs = [...new Set(sources.filter((s) => !unread.has(s)).map(Kumo.dataset))].sort();
  let groups = readDs.map((d) => ({ ds: d, nodes: sources.filter((s) => !unread.has(s) && Kumo.dataset(s) === d).sort() }));
  const unreadGroup = { ds: null, nodes: [...unread].sort() };

  const y = {}; // centre y
  const headers = [];
  function placeLayer0() {
    headers.length = 0;
    let cy = TOP;
    for (const g of groups.concat([unreadGroup])) {
      headers.push({ g, y: cy + 14 });
      cy += GROUP_HEAD;
      for (const n of g.nodes) { y[n] = cy + SRC_H / 2; cy += SRC_STEP; }
      cy += GROUP_GAP;
    }
    return cy;
  }
  // isotonic regression (pool adjacent violators) keeps order with a minimum step
  function compact(order, desired, step, top) {
    const z = order.map((k, i) => desired[k] - i * step);
    const blocks = [];
    for (let i = 0; i < z.length; i++) {
      blocks.push({ sum: z[i], n: 1 });
      while (blocks.length > 1 && blocks[blocks.length - 2].sum / blocks[blocks.length - 2].n > blocks[blocks.length - 1].sum / blocks[blocks.length - 1].n) {
        const b = blocks.pop(); blocks[blocks.length - 1].sum += b.sum; blocks[blocks.length - 1].n += b.n;
      }
    }
    let i = 0;
    for (const b of blocks) for (let j = 0; j < b.n; j++, i++) y[order[i]] = Math.max(b.sum / b.n, top) + i * step;
    // clamp could break spacing only at the start; re-run a forward pass
    for (let j = 1; j < order.length; j++) y[order[j]] = Math.max(y[order[j]], y[order[j - 1]] + step);
  }
  const mean = (a) => a.reduce((s, v) => s + v, 0) / a.length;
  function placeModels() {
    for (let L = 1; L <= maxLayer; L++) {
      const desired = {};
      for (const k of layers[L]) {
        const nb = ups[k].map((u) => y[u]);
        desired[k] = nb.length ? mean(nb) : TOP + MOD_H / 2;
      }
      compact(layers[L], desired, MOD_STEP, TOP + 8 + MOD_H / 2);
    }
  }
  function crossings() {
    const segs = edges.map((e) => [xOf(e.s), y[e.s], xOf(e.t), y[e.t]]);
    let c = 0;
    for (let i = 0; i < segs.length; i++) for (let j = i + 1; j < segs.length; j++) {
      const [a, b] = [segs[i], segs[j]];
      const lo = Math.max(a[0], b[0]), hi = Math.min(a[2], b[2]);
      if (hi - lo < 1) continue;
      const ya = (x, s) => s[1] + (s[3] - s[1]) * (x - s[0]) / (s[2] - s[0]);
      const d1 = ya(lo, a) - ya(lo, b), d2 = ya(hi, a) - ya(hi, b);
      if (d1 * d2 < 0) c++;
    }
    return c;
  }
  const bary = (k, nbrs) => { const v = nbrs.map((n) => y[n]).filter((v) => v != null); return v.length ? mean(v) : y[k]; };

  placeLayer0(); placeModels();
  let best = { c: crossings(), layers: layers.map((l) => l.slice()), groups: groups.map((g) => ({ ds: g.ds, nodes: g.nodes.slice() })) };
  for (let it = 0; it < 24; it++) {
    // down sweep
    for (let L = 1; L <= maxLayer; L++) {
      const b = {}; for (const k of layers[L]) b[k] = bary(k, ups[k]);
      layers[L].sort((p, q) => b[p] - b[q]);
      placeModels();
    }
    // up sweep
    for (let L = maxLayer - 1; L >= 1; L--) {
      const b = {}; for (const k of layers[L]) b[k] = downs[k].length ? bary(k, downs[k]) : y[k];
      layers[L].sort((p, q) => b[p] - b[q]);
      placeModels();
    }
    const b0 = {}; for (const g of groups) for (const n of g.nodes) b0[n] = bary(n, downs[n]);
    for (const g of groups) { g.nodes.sort((p, q) => b0[p] - b0[q]); g.b = mean(g.nodes.map((n) => b0[n])); }
    groups.sort((p, q) => p.b - q.b);
    placeLayer0(); placeModels();
    const c = crossings();
    if (c < best.c) best = { c, layers: layers.map((l) => l.slice()), groups: groups.map((g) => ({ ds: g.ds, nodes: g.nodes.slice() })) };
  }
  for (let L = 0; L <= maxLayer; L++) layers[L] = best.layers[L];
  groups = best.groups;
  const H0 = placeLayer0(); placeModels();
  let H = H0;
  for (const k of models) H = Math.max(H, y[k] + MOD_H / 2 + 12);
  const W = PADX * 2 + maxLayer * PITCH + NW;

  // ---------- render ----------
  const host = document.getElementById("graph");
  const root = svg("svg", { width: W, height: H, viewBox: `0 0 ${W} ${H}`, role: "group", "aria-label": `Pipeline map: ${all.length} tables in ${maxLayer + 1} layers` });
  for (let L = 0; L <= maxLayer; L++) {
    const n = L === 0 ? sources.length : layers[L].length;
    root.append(svg("text", { class: "colhead", x: PADX + L * PITCH, y: 16, text: L === 0 ? `Sources · ${n}` : `Layer ${L} · ${n}` }));
  }
  for (const h of headers) {
    const g = svg("g", {});
    if (h.g.ds) {
      g.append(svg("circle", { cx: PADX + 4, cy: h.y - 4, r: 4, style: `fill:${Kumo.datasetColor(h.g.ds)}` }));
      g.append(svg("text", { class: "grouphead", x: PADX + 13, y: h.y, text: h.g.ds }));
    } else g.append(svg("text", { class: "grouphead unread-head", x: PADX, y: h.y, text: `Declared, read by no model · ${h.g.nodes.length}` }));
    root.append(g);
  }
  const edgeG = svg("g", { "aria-hidden": "true" });
  const edgeEls = edges.map((e) => {
    const x1 = xOf(e.s) + NW, y1 = y[e.s], x2 = xOf(e.t), y2 = y[e.t];
    const dx = Math.max(30, (x2 - x1) * 0.45);
    const p = svg("path", { class: "edge", d: `M${x1},${y1} C${x1 + dx},${y1} ${x2 - dx},${y2} ${x2},${y2}` });
    edgeG.append(p);
    return p;
  });
  root.append(edgeG);
  const nodeG = svg("g", {});
  root.append(nodeG);
  host.append(root);

  function fit(textEl, max) {
    const full = textEl.textContent;
    if (textEl.getComputedTextLength() <= max) return;
    let s = full;
    while (s.length > 4 && textEl.getComputedTextLength() > max) { s = s.slice(0, -1); textEl.textContent = s + "…"; }
  }
  function glyph(kind, cx, cy) {
    if (kind === "view") return svg("circle", { class: "glyph hollow", cx, cy, r: 3.6 });
    if (kind === "assertion") return svg("path", { class: "glyph", d: `M${cx},${cy - 4.6} L${cx + 4.6},${cy} L${cx},${cy + 4.6} L${cx - 4.6},${cy} Z` });
    if (kind === "source") return null;
    return svg("rect", { class: "glyph", x: cx - 3.6, y: cy - 3.6, width: 7.2, height: 7.2, rx: 1 });
  }
  const nodeEls = {};
  for (const k of all) {
    const src = Kumo.isSource(k), h = src ? SRC_H : MOD_H, x = xOf(k), top = y[k] - h / 2, kind = kindOf(k);
    const g = svg("g", {
      class: "node" + (src ? " src" : "") + (unread.has(k) ? " unread" : ""), transform: `translate(${x},${top})`,
      tabindex: 0, role: "button", "aria-pressed": "false",
      "aria-label": `${Kumo.short(k)}, ${kind}${src ? "" : ", layer " + layerOf[k]}, reads ${ups[k].length}, read by ${downs[k].length}`,
    });
    g.append(svg("rect", { class: "box", width: NW, height: h, rx: 5 }));
    g.append(svg("rect", { x: 0, y: 0, width: 4, height: h, rx: 1.5, style: `fill:${Kumo.datasetColor(k)}` }));
    const gl = glyph(kind, NW - 11, h / 2);
    if (gl) g.append(gl);
    nodeG.append(g);
    if (src) {
      const t = svg("text", { class: "src-label", x: 11, y: h / 2 + 4, text: Kumo.table(k) });
      g.append(t); fit(t, NW - 18);
    } else {
      const t1 = svg("text", { class: "ds", x: 11, y: 13, text: Kumo.dataset(k) });
      const t2 = svg("text", { x: 11, y: 27, text: Kumo.table(k) });
      g.append(t1, t2); fit(t1, NW - 30); fit(t2, NW - 26);
    }
    nodeEls[k] = g;
    g.addEventListener("mouseenter", (ev) => { hover = k; paint(); tipShow(k, ev); });
    g.addEventListener("mousemove", (ev) => tipMove(ev));
    g.addEventListener("mouseleave", () => { hover = null; paint(); tipHide(); });
    g.addEventListener("focus", () => { hover = k; paint(); tipShow(k, null, g); });
    g.addEventListener("blur", () => { hover = null; paint(); tipHide(); });
    g.addEventListener("click", () => select(pinned === k ? null : k));
    g.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); select(pinned === k ? null : k); }
      if (ev.key === "Escape") select(null);
    });
  }

  // ---------- tooltip ----------
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function tipShow(k, ev, anchor) {
    const d = D[k] || {};
    tip.innerHTML = `<b class="mono">${Kumo.esc(Kumo.short(k))}</b><div class="t-sub">${kindOf(k)}${Kumo.isSource(k) ? "" : " · layer " + layerOf[k]} · reads ${ups[k].length} · read by ${downs[k].length} · ${upAll[k].size} upstream / ${downAll[k].size} downstream in total</div>` +
      (d.answer ? `<div class="t-ans">${Kumo.esc(d.answer)}</div>` : "");
    tip.hidden = false;
    if (ev) tipMove(ev);
    else if (anchor) { const r = anchor.getBoundingClientRect(); place(r.right + 8, r.top); }
  }
  function tipMove(ev) { place(ev.clientX + 14, ev.clientY + 14); }
  function place(x, yy) {
    const r = tip.getBoundingClientRect();
    if (x + r.width > innerWidth - 8) x = Math.max(8, x - r.width - 28);
    if (yy + r.height > innerHeight - 8) yy = Math.max(8, innerHeight - r.height - 8);
    tip.style.left = x + "px"; tip.style.top = yy + "px";
  }
  function tipHide() { tip.hidden = true; }

  // ---------- state ----------
  let hover = null, pinned = null;
  const hiddenDs = new Set();
  function paint() {
    const f = hover || pinned;
    root.classList.toggle("focusing", !!f);
    const upS = f ? upAll[f] : null, downS = f ? downAll[f] : null;
    for (const k of all) {
      const n = nodeEls[k];
      n.classList.toggle("lit", !!f && (k === f || upS.has(k) || downS.has(k)));
      n.classList.toggle("center", k === pinned || k === hover);
      n.setAttribute("aria-pressed", k === pinned ? "true" : "false");
      n.classList.toggle("off", hiddenDs.has(Kumo.dataset(k)));
    }
    edges.forEach((e, i) => {
      const p = edgeEls[i];
      const isUp = !!f && (e.t === f || upS.has(e.t)) && (e.s === f || upS.has(e.s));
      const isDown = !!f && (e.s === f || downS.has(e.s)) && (e.t === f || downS.has(e.t));
      p.classList.toggle("up", isUp);
      p.classList.toggle("down", isDown && !isUp);
      p.classList.toggle("off", hiddenDs.has(Kumo.dataset(e.s)) || hiddenDs.has(Kumo.dataset(e.t)));
    });
  }
  function select(k) {
    pinned = k;
    paint();
    renderInspector(k);
    document.getElementById("status").textContent = k ? `Pinned ${Kumo.short(k)}: ${upAll[k].size} upstream, ${downAll[k].size} downstream. Esc clears.` : "Hover a node to trace it; click to pin.";
  }
  document.getElementById("clear").addEventListener("click", () => select(null));
  document.addEventListener("keydown", (ev) => { if (ev.key === "Escape" && pinned && document.activeElement && document.activeElement.tagName !== "INPUT") select(null); });

  // ---------- search ----------
  const q = document.getElementById("q");
  const dl = document.getElementById("names");
  for (const k of all.slice().sort((a, b) => Kumo.short(a).localeCompare(Kumo.short(b)))) dl.append(el("option", { value: Kumo.short(k) }));
  q.addEventListener("input", () => {
    const s = q.value.trim().toLowerCase();
    let hits = 0, exact = null;
    for (const k of all) {
      const m = !!s && Kumo.short(k).toLowerCase().includes(s);
      nodeEls[k].classList.toggle("match", m);
      if (m) hits++;
      if (Kumo.short(k).toLowerCase() === s) exact = k;
    }
    if (exact) { select(exact); scrollToNode(exact); }
    else document.getElementById("status").textContent = s ? `${hits} match${hits === 1 ? "" : "es"} outlined` : "";
  });
  q.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter") return;
    const s = q.value.trim().toLowerCase();
    const k = all.find((k) => Kumo.short(k).toLowerCase().includes(s));
    if (k) { select(k); scrollToNode(k); }
  });
  function scrollToNode(k) {
    const x = xOf(k);
    if (x < host.scrollLeft || x + NW > host.scrollLeft + host.clientWidth) host.scrollLeft = Math.max(0, x - 40);
  }

  // ---------- legend ----------
  const legend = document.getElementById("legend");
  const dsAll = Kumo.datasets();
  for (const d of dsAll) {
    const n = all.filter((k) => Kumo.dataset(k) === d).length;
    if (!n) continue;
    const b = el("button", { class: "chip", type: "button", "aria-pressed": "true", title: `Show or hide ${d}` },
      el("span", { class: "dot", style: `background:${Kumo.datasetColor(d)}` }), d, el("span", { class: "count", text: String(n) }));
    b.addEventListener("click", () => {
      if (hiddenDs.has(d)) hiddenDs.delete(d); else hiddenDs.add(d);
      b.setAttribute("aria-pressed", hiddenDs.has(d) ? "false" : "true");
      paint();
    });
    legend.append(b);
  }
  const kinds = document.getElementById("kinds");
  const mini = (kind) => {
    const s = svg("svg", { width: 16, height: 14, "aria-hidden": "true" });
    if (kind === "source") s.append(svg("rect", { x: 1, y: 2, width: 14, height: 10, rx: 2, style: "fill:none;stroke:var(--ink-3);stroke-dasharray:3 2" }));
    else s.append(glyph(kind, 8, 7));
    s.classList.add("node");
    return s;
  };
  const kc = {}; for (const k of all) kc[kindOf(k)] = (kc[kindOf(k)] || 0) + 1;
  for (const kind of ["source", "view", "table", "assertion", "incremental", "operation"]) if (kc[kind]) kinds.append(el("span", {}, mini(kind), `${kind} · ${kc[kind]}`));
  const lineKey = (dash) => { const s = svg("svg", { width: 26, height: 10, "aria-hidden": "true" }); s.append(svg("line", { x1: 1, y1: 5, x2: 25, y2: 5, style: `stroke:var(--ink);stroke-width:1.6${dash ? ";stroke-dasharray:5 3" : ""}` })); return s; };
  kinds.append(el("span", {}, lineKey(false), "upstream of selection"), el("span", {}, lineKey(true), "downstream of selection"));

  // ---------- inspector ----------
  const insp = document.getElementById("inspector");
  function linkList(keys) {
    if (!keys.length) return el("span", { class: "faint small", text: "none" });
    return el("div", { class: "links" }, keys.map((k) => {
      const b = el("button", { type: "button", title: `Select ${Kumo.short(k)}` }, el("span", { class: "dot", style: `background:${Kumo.datasetColor(k)}` }), Kumo.short(k));
      b.addEventListener("click", () => { select(k); scrollToNode(k); });
      return b;
    }));
  }
  function renderInspector(k) {
    insp.textContent = "";
    if (!k) {
      insp.append(el("p", { class: "label", text: "describe_table" }), el("h2", { text: "Nothing selected" }),
        el("p", { class: "answer", text: "Click a node, or find one by name, to read what KumoSQL knows about it." }));
      return;
    }
    const d = D[k] || {};
    const kind = kindOf(k);
    const chips = el("div", { class: "chips" },
      el("span", { class: "chip" }, el("span", { class: "dot", style: `background:${Kumo.datasetColor(k)}` }), Kumo.dataset(k)),
      el("span", { class: "chip", text: kind }),
      Kumo.isSource(k) ? el("span", { class: "chip", text: unread.has(k) ? "not read by any model" : "declared source" }) : el("span", { class: "chip", text: "layer " + layerOf[k] }),
      ...(d.tags || []).map((t) => el("span", { class: "chip faint", text: "#" + t })));
    const left = el("div", {},
      el("p", { class: "label", text: "describe_table" }),
      el("h2", { class: "mono", text: Kumo.short(k) }),
      chips,
      el("p", { class: "answer", text: d.answer || "No describe_table answer for this table." }));
    const dl = el("dl", {});
    const row = (t, v) => { if (v == null || v === "") return; dl.append(el("dt", { text: t }), el("dd", {}, v)); };
    row("File", d.file ? el("code", { text: d.file }) : null);
    row("Role", d.role);
    row("Grain", d.grain_status ? (d.grain && d.grain.length ? d.grain.join(", ") + " (" + d.grain_status + ")" : d.grain_status) : null);
    row("Rows comparable", d.rows_comparable == null ? null : d.rows_comparable ? "yes" : "no");
    row("Total reach", `${upAll[k].size} upstream · ${downAll[k].size} downstream`);
    left.append(dl);
    left.append(el("h3", { text: `Reads · ${ups[k].length}` }), linkList(ups[k]));
    left.append(el("h3", { text: `Read by · ${downs[k].length}` }), linkList(downs[k]));
    if (d.own_filters && d.own_filters.length) left.append(el("h3", { text: "Own filters" }), el("ul", { class: "plain mono small" }, d.own_filters.map((f) => el("li", { text: f }))));
    if (d.unknown && d.unknown.length) left.append(el("h3", { text: "Not known" }), el("ul", { class: "plain" }, d.unknown.map((u) => el("li", {}, el("b", { text: u.what + ": " }), u.reason))));

    const right = el("div", {});
    if (Kumo.isSource(k)) {
      const cols = (P.sources[k] && P.sources[k].columns) || [];
      right.append(el("h3", { text: `Declared columns · ${cols.length}` }));
      const docs = (P.column_docs && P.column_docs[k]) || {};
      const t = el("table", { class: "cols" }, cols.map((c) => el("tr", {}, el("td", { text: c }), el("td", { class: "note", text: (docs[c] && docs[c].description) || "" }))));
      right.append(t);
      right.append(el("div", { class: "note-box", text: "describe_table reports no columns for sources because no source schema was supplied; these names come from the Dataform declaration." }));
    } else {
      const unused = new Set(d.unused_columns || []);
      const notes = {};
      for (const line of d.column_notes || []) { const i = line.indexOf(": "); if (i > 0) notes[line.slice(0, i)] = line.slice(i + 2); }
      const lines = d.columns || [];
      right.append(el("h3", { text: `Columns · ${lines.length}` + (unused.size ? ` · ${unused.size} read by nothing` : "") }));
      right.append(el("table", { class: "cols" }, lines.map((line) => {
        const i = line.indexOf(" = ");
        const name = i > 0 ? line.slice(0, i) : line, meaning = i > 0 ? line.slice(i + 3) : "";
        return el("tr", {},
          el("td", {}, name, unused.has(name) ? el("span", { class: "tag", text: "unused" }) : null),
          el("td", {}, notes[name] ? el("div", { class: "note", text: notes[name] }) : null, el("div", { class: "meaning", text: meaning })));
      })));
    }
    insp.append(el("div", { class: "body" }, left, right));
  }

  select("monorail-sample.finance_reporting_company_dev.department_cost_monthly");
  document.getElementById("status").textContent = "Pinned finance_reporting.department_cost_monthly. Hover any node to trace it; click to pin.";
})();
