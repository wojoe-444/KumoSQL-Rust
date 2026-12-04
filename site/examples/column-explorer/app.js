/* Example 06: column lineage explorer. Upstream from traces.pipeline hops, downstream from a
 * reverse index of lineage.explain sources. Hand-rolled layered layout, inline SVG. */
(function () {
  "use strict";
  const K = window.KUMO, P = K.project, L = K.lineage, TR = K.traces;
  const { el, svg, esc, short } = Kumo;

  const SEP = "\u0001";
  const ck = (t, c) => t + SEP + c;
  const split = (k) => { const i = k.indexOf(SEP); return [k.slice(0, i), k.slice(i + 1)]; };
  const label = (k) => { const [t, c] = split(k); return short(t) + "." + c; };
  const TRANSFORMS = ["passthrough", "rename", "computed", "aggregated", "windowed", "literal", "union", "unknown"];
  const KIND_LETTER = { where: "W", join: "J", exists: "E", having: "H", qualify: "Q", in_subquery: "I" };

  // ---- indexes -------------------------------------------------------------------------
  const EX = new Map();
  const REV = new Map();
  for (const e of L.explain) {
    const k = ck(e.column.table, e.column.column);
    EX.set(k, e.lineage);
    for (const s of e.lineage.sources || []) {
      const sk = ck(s.table, s.column);
      if (!REV.has(sk)) REV.set(sk, []);
      REV.get(sk).push(k);
    }
  }
  const byLabel = new Map();
  for (const k of EX.keys()) byLabel.set(label(k), k);
  for (const [sk, s] of Object.entries(P.sources)) for (const c of s.columns || []) byLabel.set(label(ck(sk, c)), ck(sk, c));
  const traceOf = (k) => { const [t, c] = split(k); return TR.pipeline[t + "." + c]; };
  const mcpOf = (k) => { const [t, c] = split(k); return TR.mcp[t + "." + c]; };
  const docOf = (k) => { const [t, c] = split(k); const d = (P.column_docs[t] || {})[c]; return d && d.description; };

  function hopInfo(h) {
    const filters = [];
    for (const f of h.where || []) filters.push(Object.assign({ kind: "where" }, f));
    for (const f of h.join_on || []) filters.push(Object.assign({ kind: "join" }, f));
    for (const f of h.exists || []) filters.push(Object.assign({ kind: "exists" }, f));
    return { transform: h.transform, expression: h.expression, agg: h.aggregation_keys, part: null, steps: h.steps || [], status: h.status, reason: h.reason, filters };
  }
  function explainInfo(k) {
    const l = EX.get(k);
    if (!l) return null;
    const filters = (l.filters || []).map((f) => Object.assign({}, f, { columns: (f.columns || []).map((c) => ({ node: c.table, column: c.column })) }));
    return { transform: l.transform, expression: l.expression, agg: l.aggregation_keys, part: l.partition_keys, steps: l.steps || [], status: l.status, reason: l.reason, filters };
  }

  // ---- graph -----------------------------------------------------------------------------
  function buildGraph(sel, mode) {
    const nodes = new Map();
    const edges = [];
    const seenEdge = new Set();
    const add = (k, role) => {
      let n = nodes.get(k);
      if (!n) { n = { key: k, role, info: null }; nodes.set(k, n); }
      else if (n.role !== role && n.role !== "sel") n.role = "both";
      return n;
    };
    const edge = (from, to, info) => {
      const id = from + ">" + to;
      if (seenEdge.has(id)) return;
      seenEdge.add(id);
      edges.push({ from, to, info });
    };
    const s = add(sel, "sel");
    s.info = explainInfo(sel);
    if (mode !== "down") {
      const tr = traceOf(sel);
      for (const h of (tr && tr.hops) || []) {
        const tk = ck(h.model, h.column.slice(h.model.length + 1));
        const n = add(tk, "up");
        n.info = hopInfo(h);
        for (const src of h.sources || []) { add(ck(src.node, src.column), "up"); edge(ck(src.node, src.column), tk, n.info); }
      }
    }
    if (mode !== "up") {
      const queue = [sel];
      const seen = new Set(queue);
      while (queue.length) {
        const k = queue.shift();
        for (const t of REV.get(k) || []) {
          const n = add(t, "down");
          if (!n.info) n.info = explainInfo(t);
          edge(k, t, n.info);
          if (!seen.has(t)) { seen.add(t); queue.push(t); }
        }
      }
    }
    for (const n of nodes.values()) if (!n.info && EX.has(n.key) && n.role !== "up") n.info = explainInfo(n.key);
    return { nodes, edges };
  }

  // ---- layout ----------------------------------------------------------------------------
  const BOXW = 228, HEAD = 40, ROW = 22, PADB = 6, GAPY = 16, TOP = 34, PADX = 18;
  let GAPX = 96; // set per render so typical graphs fit the panel width
  function layout(g) {
    const tables = new Map();
    for (const n of g.nodes.values()) {
      const [t] = split(n.key);
      if (!tables.has(t)) tables.set(t, { key: t, rows: [] });
      tables.get(t).rows.push(n);
    }
    const layerVals = [...new Set([...tables.keys()].map((t) => Kumo.layer(t)))].sort((a, b) => a - b);
    const nl = layerVals.length;
    GAPX = nl > 1 ? Math.max(56, Math.min(130, Math.floor((scroller.clientWidth - 2 * PADX - nl * BOXW) / (nl - 1)))) : 96;
    const cols = layerVals.map((lv) => ({ lv, tables: [] }));
    for (const t of tables.values()) {
      t.li = layerVals.indexOf(Kumo.layer(t.key));
      cols[t.li].tables.push(t);
      t.rows.sort((a, b) => split(a.key)[1].localeCompare(split(b.key)[1]));
    }
    for (const c of cols) c.tables.sort((a, b) => short(a.key).localeCompare(short(b.key)));
    const nb = new Map();
    for (const e of g.edges) {
      if (!nb.has(e.from)) nb.set(e.from, []);
      if (!nb.has(e.to)) nb.set(e.to, []);
      nb.get(e.from).push(e.to);
      nb.get(e.to).push(e.from);
    }
    const pos = new Map();
    let maxH = 0;
    function place() {
      maxH = 0;
      for (const c of cols) {
        c.h = c.tables.reduce((s, t) => s + HEAD + t.rows.length * ROW + PADB, 0) + GAPY * Math.max(0, c.tables.length - 1);
        maxH = Math.max(maxH, c.h);
      }
      for (const c of cols) {
        let y = TOP + (maxH - c.h) / 2;
        const x = PADX + cols.indexOf(c) * (BOXW + GAPX);
        for (const t of c.tables) {
          t.x = x; t.y = y; t.h = HEAD + t.rows.length * ROW + PADB;
          t.rows.forEach((r, i) => pos.set(r.key, { x, y: y + HEAD + i * ROW + ROW / 2 }));
          y += t.h + GAPY;
        }
      }
    }
    const bary = (k) => {
      const ns = nb.get(k) || [];
      if (!ns.length) return pos.get(k).y;
      return ns.reduce((s, o) => s + pos.get(o).y, 0) / ns.length;
    };
    place();
    for (let it = 0; it < 6; it++) {
      for (const c of cols) {
        for (const t of c.tables) {
          const b = new Map(t.rows.map((r) => [r.key, bary(r.key)]));
          t.rows.sort((a, z) => b.get(a.key) - b.get(z.key));
          t.b = t.rows.reduce((s, r) => s + b.get(r.key), 0) / t.rows.length;
        }
        c.tables.sort((a, z) => a.b - z.b);
      }
      place();
    }
    const width = PADX * 2 + cols.length * BOXW + (cols.length - 1) * GAPX;
    return { cols, tables, pos, width, height: TOP + maxH + 20 };
  }

  // ---- tooltip ---------------------------------------------------------------------------
  const tip = el("div", { class: "tooltip", role: "tooltip", hidden: true });
  document.body.append(tip);
  function showTip(html, x, y) {
    tip.innerHTML = html;
    tip.hidden = false;
    const r = tip.getBoundingClientRect();
    let left = x + 14, top = y + 14;
    if (left + r.width > window.innerWidth - 8) left = Math.max(8, x - r.width - 14);
    if (top + r.height > window.innerHeight - 8) top = Math.max(8, y - r.height - 14);
    tip.style.left = left + "px";
    tip.style.top = top + "px";
  }
  const hideTip = () => { tip.hidden = true; };
  const tchip = (t) => '<span class="tchip"><i style="background:' + Kumo.transformColor(t) + '"></i>' + esc(t || "unknown") + "</span>";
  function infoHtml(info) {
    if (!info) return '<div class="row2">Declared source column. KumoSQL reads it but does not define it.</div>';
    let h = "";
    if (info.status && info.status !== "traced") h += '<div class="row2 warn">Status ' + esc(info.status) + (info.reason ? ": " + esc(info.reason) : "") + "</div>";
    if (info.expression) h += "<pre>" + esc(info.expression) + "</pre>";
    if (info.agg && info.agg.length) h += '<div class="row2">GROUP BY <code>' + info.agg.map(esc).join("</code>, <code>") + "</code></div>";
    if (info.part && info.part.length) h += '<div class="row2">PARTITION BY <code>' + info.part.map(esc).join("</code>, <code>") + "</code></div>";
    if (info.steps && info.steps.length) {
      h += '<div class="row2">Steps</div><ul>' + info.steps.slice(0, 6).map((s) => "<li>" + esc(s.scope) + ": <code>" + esc(s.expression || s.reference || "") + "</code></li>").join("") + "</ul>";
    }
    if (info.filters && info.filters.length) {
      h += '<div class="row2">' + info.filters.length + " row condition" + (info.filters.length === 1 ? "" : "s") + "</div><ul>" +
        info.filters.slice(0, 5).map((f) => "<li>" + esc(f.kind) + ": <code>" + esc(trunc(f.condition, 90)) + "</code>" + (f.effect && f.effect !== "limits_rows" ? " (" + esc(f.effect) + ")" : "") + "</li>").join("") +
        (info.filters.length > 5 ? "<li>and " + (info.filters.length - 5) + " more</li>" : "") + "</ul>";
    }
    return h;
  }
  const trunc = (s, n) => { s = String(s || ""); return s.length > n ? s.slice(0, n - 1) + "…" : s; };

  // ---- render ----------------------------------------------------------------------------
  const svgEl = document.getElementById("graph");
  const scroller = document.getElementById("scroller");
  let state = { sel: null, mode: "both" };

  function render() {
    const g = buildGraph(state.sel, state.mode);
    const lay = layout(g);
    svgEl.replaceChildren();
    svgEl.setAttribute("width", lay.width);
    svgEl.setAttribute("height", lay.height);
    svgEl.setAttribute("viewBox", "0 0 " + lay.width + " " + lay.height);
    svgEl.setAttribute("aria-label", "Lineage of " + label(state.sel) + ": " + g.nodes.size + " columns in " + lay.tables.size + " tables");

    // adjacency for highlight
    const ins = new Map(), outs = new Map();
    for (const e of g.edges) {
      (outs.get(e.from) || outs.set(e.from, []).get(e.from)).push(e);
      (ins.get(e.to) || ins.set(e.to, []).get(e.to)).push(e);
    }
    // ancestors and descendants of k inside the drawn graph
    const connected = (k) => {
      const set = new Set([k]);
      const up = [k], dn = [k], seenDn = new Set([k]);
      while (up.length) { const x = up.pop(); for (const e of ins.get(x) || []) if (!set.has(e.from)) { set.add(e.from); up.push(e.from); } }
      while (dn.length) { const x = dn.pop(); for (const e of outs.get(x) || []) if (!seenDn.has(e.to)) { seenDn.add(e.to); dn.push(e.to); } }
      for (const v of seenDn) set.add(v);
      return set;
    };

    // layer headings
    lay.cols.forEach((c, i) => {
      const x = PADX + i * (BOXW + GAPX);
      const allSrc = c.tables.every((t) => Kumo.isSource(t.key));
      svgEl.append(svg("text", { class: "colhead", x, y: 18, text: allSrc ? "Declared sources" : "Depth " + c.lv }));
    });

    const edgeLayer = svg("g", {});
    const boxLayer = svg("g", {});
    svgEl.append(edgeLayer, boxLayer);

    const edgeEls = [];
    for (const e of g.edges) {
      const a = lay.pos.get(e.from), b = lay.pos.get(e.to);
      const x1 = a.x + BOXW, y1 = a.y, x2 = b.x, y2 = b.y;
      const dx = Math.max(40, (x2 - x1) / 2);
      const d = "M" + x1 + "," + y1 + " C" + (x1 + dx) + "," + y1 + " " + (x2 - dx) + "," + y2 + " " + x2 + "," + y2;
      const color = Kumo.transformColor(e.info && e.info.transform);
      const p = svg("path", { class: "edge", d, stroke: color });
      const port = svg("circle", { class: "port", cx: x2, cy: y2, r: 3, fill: color });
      const hit = svg("path", { class: "edge-hit", d });
      const html = () => "<h4>" + esc(label(e.from)) + " → " + esc(label(e.to)) + "</h4>" + tchip(e.info && e.info.transform) + infoHtml(e.info);
      hit.addEventListener("mousemove", (ev) => showTip(html(), ev.clientX, ev.clientY));
      hit.addEventListener("mouseleave", hideTip);
      edgeLayer.append(p, hit, port);
      edgeEls.push({ e, p, port });
    }

    const rowEls = new Map();
    for (const t of lay.tables.values()) {
      const src = Kumo.isSource(t.key);
      const box = svg("g", { class: "box" + (src ? " src" : "") });
      box.append(svg("rect", { class: "frame", x: t.x, y: t.y, width: BOXW, height: t.h, rx: 6 }));
      box.append(svg("rect", { x: t.x, y: t.y + 6, width: 3, height: HEAD - 12, rx: 1.5, fill: Kumo.datasetColor(t.key) }));
      const m = P.models[t.key];
      box.append(svg("text", { class: "ds", x: t.x + 12, y: t.y + 15, text: Kumo.dataset(t.key) + " · " + (src ? "source" : m ? m.kind : "") }));
      const tn = svg("text", { class: "tn", x: t.x + 12, y: t.y + 31, text: trunc(Kumo.table(t.key), 32) });
      tn.append(svg("title", { text: short(t.key) }));
      box.append(tn);
      box.append(svg("line", { class: "sep", x1: t.x, x2: t.x + BOXW, y1: t.y + HEAD - 2, y2: t.y + HEAD - 2 }));
      t.rows.forEach((n, i) => {
        const y = t.y + HEAD + i * ROW;
        const col = split(n.key)[1];
        const isSel = n.key === state.sel;
        const row = svg("g", { class: "row" + (isSel ? " sel" : ""), tabindex: 0, role: "button", "aria-label": label(n.key) + (isSel ? " (selected)" : ", select") });
        row.append(svg("rect", { class: "hit", x: t.x + 1, y: y, width: BOXW - 2, height: ROW }));
        if (isSel) row.append(svg("rect", { class: "mark", x: t.x + 1, y: y + 3, width: 3, height: ROW - 6, rx: 1.5 }));
        // badges, right aligned
        let bx = t.x + BOXW - 8;
        const info = n.info;
        if (info && info.status === "unknown") {
          row.append(svg("text", { class: "unk", x: bx, y: y + 15, "text-anchor": "end", text: "?" }));
          bx -= 12;
        }
        if (info && info.filters && info.filters.length) {
          const counts = {};
          for (const f of info.filters) counts[f.kind] = (counts[f.kind] || 0) + 1;
          for (const kind of Object.keys(counts).sort().reverse()) {
            const txt = (KIND_LETTER[kind] || kind[0].toUpperCase()) + counts[kind];
            const w = txt.length * 6 + 6;
            bx -= w;
            row.append(svg("rect", { class: "badge", x: bx, y: y + 5, width: w, height: 13, rx: 3 }));
            row.append(svg("text", { class: "badge", x: bx + w / 2, y: y + 15, "text-anchor": "middle", text: txt }));
            bx -= 4;
          }
        }
        const room = Math.floor((bx - (t.x + 12) - 4) / 6.95);
        row.append(svg("text", { class: "cn", x: t.x + 12, y: y + 15, text: trunc(col, room) }));
        const html = () => "<h4>" + esc(label(n.key)) + "</h4>" + (info ? tchip(info.transform) : "") + infoHtml(info) +
          (isSel ? "" : '<div class="row2 faint">Click to explore this column</div>');
        row.addEventListener("mouseenter", (ev) => { focusOn(n.key); showTip(html(), ev.clientX, ev.clientY); });
        row.addEventListener("mousemove", (ev) => showTip(html(), ev.clientX, ev.clientY));
        row.addEventListener("mouseleave", () => { unfocus(); hideTip(); });
        row.addEventListener("focus", () => { focusOn(n.key); const r = row.getBoundingClientRect(); showTip(html(), r.right - 40, r.bottom - 6); });
        row.addEventListener("blur", () => { unfocus(); hideTip(); });
        row.addEventListener("click", () => { if (!isSel) select(n.key, true); });
        row.addEventListener("keydown", (ev) => { if (ev.key === "Enter" || ev.key === " ") { ev.preventDefault(); if (!isSel) select(n.key, true); } });
        rowEls.set(n.key, row);
        box.append(row);
      });
      boxLayer.append(box);
    }

    function focusOn(k) {
      const set = connected(k);
      svgEl.classList.add("focus");
      for (const [key, r] of rowEls) r.classList.toggle("dim", !set.has(key));
      for (const { e, p, port } of edgeEls) {
        const on = set.has(e.from) && set.has(e.to);
        p.classList.toggle("dim", !on); port.classList.toggle("dim", !on); p.classList.toggle("hot", on);
      }
    }
    function unfocus() {
      svgEl.classList.remove("focus");
      for (const r of rowEls.values()) r.classList.remove("dim");
      for (const { p, port } of edgeEls) { p.classList.remove("dim", "hot"); port.classList.remove("dim"); }
    }

    if (g.nodes.size === 1) {
      svgEl.setAttribute("height", 120);
      svgEl.append(svg("text", { class: "colhead", x: PADX + BOXW + 24, y: TOP + 34, text: state.mode === "up" ? "No upstream columns: this column is a literal or could not be traced." : "Nothing in the project reads this column." }));
    }

    // scroll so the selected row is in view
    const sp = lay.pos.get(state.sel);
    requestAnimationFrame(() => {
      // scroll only when the selected row would otherwise be out of view
      if (sp.x < scroller.scrollLeft || sp.x + BOXW > scroller.scrollLeft + scroller.clientWidth) scroller.scrollLeft = Math.max(0, sp.x + BOXW / 2 - scroller.clientWidth / 2);
      if (sp.y < scroller.scrollTop + 20 || sp.y > scroller.scrollTop + scroller.clientHeight - 20) scroller.scrollTop = Math.max(0, sp.y - scroller.clientHeight / 2);
    });

    renderLegend(g);
    renderSummary(g);
    renderFilters(g, lay);
  }

  function renderLegend(g) {
    const present = new Set(g.edges.map((e) => (e.info && e.info.transform) || "unknown"));
    const lg = document.getElementById("legend");
    lg.replaceChildren(...TRANSFORMS.map((t) => el("span", { style: present.has(t) ? null : "opacity:.4" }, el("i", { style: "background:" + Kumo.transformColor(t) }), t)));
  }

  function renderSummary(g) {
    const k = state.sel;
    const [t, c] = split(k);
    const info = explainInfo(k);
    const box = document.getElementById("summary");
    const model = P.models[t];
    const tr = traceOf(k);
    const mcp = mcpOf(k);
    const downAll = (() => { const s = new Set(); const q = [k]; while (q.length) { const x = q.pop(); for (const y of REV.get(x) || []) if (!s.has(y)) { s.add(y); q.push(y); } } return s; })();
    const downTables = new Set([...downAll].map((x) => split(x)[0]));
    const left = el("div", {});
    left.append(el("div", { class: "tbl" }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(t) }), short(t), el("span", { class: "faint" }, "· " + (model ? model.kind : "declared source"))));
    left.append(el("h2", { text: c }));
    const doc = docOf(k);
    const line = el("div", { class: "keys" });
    if (info) line.innerHTML = tchip(info.transform) + (info.status !== "traced" ? ' <span class="warn small">status ' + esc(info.status) + (info.reason ? " · " + esc(info.reason) : "") + "</span>" : "");
    else line.innerHTML = '<span class="tchip">declared source column</span>';
    left.append(line);
    if (doc) left.append(el("p", { class: "small muted", style: "margin-top:8px" }, doc));
    if (mcp) left.append(el("p", { class: "answer" }, el("span", { class: "label" }, "MCP trace_column  "), mcp.answer));
    if (info && info.expression) left.append(el("pre", {}, el("code", { text: info.expression })));
    if (info && ((info.agg && info.agg.length) || (info.part && info.part.length))) {
      const keys = el("div", { class: "keys" });
      if (info.agg && info.agg.length) keys.innerHTML += '<span class="label">Group by</span> ' + info.agg.map((a) => "<code>" + esc(a) + "</code>").join(" ");
      if (info.part && info.part.length) keys.innerHTML += ' <span class="label">Partition by</span> ' + info.part.map((a) => "<code>" + esc(a) + "</code>").join(" ");
      left.append(keys);
    }
    const stats = el("div", { class: "stats" });
    const stat = (n, s, warn) => el("div", { class: "stat" }, el("b", { class: warn ? "warn" : null, text: String(n) }), el("span", { text: s }));
    if (tr) {
      const models = new Set(tr.hops.map((h) => h.model));
      models.delete(t);
      stats.append(stat(tr.sources.length, "ultimate source columns"), stat(models.size, "models passed through upstream"));
      stats.append(stat(tr.complete ? "complete" : "incomplete", tr.complete ? "upstream trace" : "upstream trace: " + tr.unknown.length + (tr.unknown.length === 1 ? " step" : " steps") + " could not be followed", !tr.complete));
    } else {
      stats.append(stat("source", "declared in project.sources"));
    }
    stats.append(stat(downAll.size, "model columns read it, directly or not"));
    stats.append(stat(downTables.size, "downstream tables"));
    const conds = (info && info.filters) ? info.filters.length : 0;
    stats.append(stat(conds, "row conditions on this column"));
    box.replaceChildren(left, stats);
  }

  function renderFilters(g, lay) {
    const byModel = new Map();
    for (const n of g.nodes.values()) {
      if (!n.info || !n.info.filters || !n.info.filters.length) continue;
      const [t, c] = split(n.key);
      if (!byModel.has(t)) byModel.set(t, new Map());
      const m = byModel.get(t);
      for (const f of n.info.filters) {
        const id = f.kind + "|" + f.condition + "|" + f.effect;
        if (!m.has(id)) m.set(id, { f, cols: new Set() });
        m.get(id).cols.add(c);
      }
    }
    const host = document.getElementById("filters");
    if (!byModel.size) { host.replaceChildren(el("p", { class: "small faint" }, "No row conditions reach the columns in this graph.")); return; }
    const order = [...byModel.keys()].sort((a, b) => Kumo.layer(a) - Kumo.layer(b) || short(a).localeCompare(short(b)));
    const tbl = el("table", { class: "data" });
    tbl.append(el("thead", {}, el("tr", {}, el("th", {}, "Kind"), el("th", {}, "Condition"), el("th", {}, "Effect"), el("th", {}, "Applies to drawn columns"))));
    const tb = el("tbody", {});
    for (const t of order) {
      tb.append(el("tr", { class: "grp" }, el("td", { colspan: 4 }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(t) + ";margin-right:8px" }), short(t))));
      for (const { f, cols } of byModel.get(t).values()) {
        tb.append(el("tr", {},
          el("td", {}, el("span", { class: "kind" }, f.kind)),
          el("td", {}, el("code", { text: f.condition })),
          el("td", { class: "small muted" }, (f.effect || "").replace(/_/g, " ") + (f.incremental_only ? " (incremental only)" : "")),
          el("td", { class: "small" }, [...cols].sort().join(", "))));
      }
    }
    tbl.append(tb);
    host.replaceChildren(el("div", { style: "overflow-x:auto" }, tbl));
    void lay;
  }

  // ---- controls --------------------------------------------------------------------------
  const pick = document.getElementById("pick");
  const msg = document.getElementById("pickmsg");
  const dl = document.getElementById("cols");
  const labels = [...EX.keys()].map(label).sort();
  dl.replaceChildren(...labels.map((l) => el("option", { value: l })));

  const SUGGEST = [
    "finance_reporting.department_cost_monthly.total_actual_cost_usd",
    "executive_reporting.route_cost_efficiency.modeled_cost_per_trip_usd",
    "executive_reporting.department_scorecard.budget_status",
    "org_reporting.staff_utilization_daily.labor_cost_usd",
    "cta_analytics.ridership_monthly_by_mode.boardings",
    "ops_reporting.incident_summary.avg_resolution_minutes",
  ].filter((l) => byLabel.has(l));
  const sug = document.getElementById("suggest");
  for (const l of SUGGEST) {
    const b = el("button", { type: "button", class: "chip", "data-l": l, text: l.split(".").slice(1).join(".") });
    b.addEventListener("click", () => select(byLabel.get(l), true));
    sug.append(b);
  }

  function resolve(text) {
    const q = text.trim().toLowerCase();
    if (!q) return null;
    for (const [l, k] of byLabel) if (l.toLowerCase() === q) return k;
    const hit = labels.find((l) => l.toLowerCase().endsWith("." + q)) || labels.find((l) => l.toLowerCase().includes(q));
    return hit ? byLabel.get(hit) : null;
  }
  pick.addEventListener("change", () => {
    const k = resolve(pick.value);
    if (k) select(k, true); else msg.textContent = pick.value.trim() ? "No column matches “" + pick.value.trim() + "”." : "";
  });
  pick.addEventListener("keydown", (ev) => { if (ev.key === "Enter") pick.dispatchEvent(new Event("change")); });

  const modeBtns = [...document.querySelectorAll("[data-mode]")];
  for (const b of modeBtns) b.addEventListener("click", () => { state.mode = b.dataset.mode; syncControls(); render(); });
  function syncControls() {
    for (const b of modeBtns) b.setAttribute("aria-pressed", String(b.dataset.mode === state.mode));
    pick.value = label(state.sel);
    for (const b of sug.querySelectorAll("button")) b.setAttribute("aria-current", String(b.dataset.l === label(state.sel)));
  }
  function select(k, push) {
    state.sel = k;
    msg.textContent = "";
    hideTip();
    syncControls();
    render();
    if (push) { try { history.replaceState(null, "", "#" + label(k)); } catch (e) { /* file: */ } }
  }

  const fromHash = () => { const h = decodeURIComponent(location.hash.slice(1)); return h && byLabel.get(h); };
  window.addEventListener("hashchange", () => { const k = fromHash(); if (k && k !== state.sel) select(k, false); });
  select(fromHash() || byLabel.get(SUGGEST[0]), false);
})();
