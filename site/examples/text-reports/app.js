/* Example 23: Text and Markdown reports. */
(function () {
  "use strict";
  const K = Kumo.data, P = Kumo.project, T = K.tables, TR = K.traces, I = K.impact;
  const el = Kumo.el, svg = Kumo.svg, esc = Kumo.esc;
  const $ = (s) => document.querySelector(s);
  const sh = (k) => Kumo.short(k);
  const splitCol = (key) => { const i = key.lastIndexOf("."); return { table: key.slice(0, i), column: key.slice(i + 1) }; };
  const shCol = (key) => { const c = splitCol(key); return sh(c.table) + "." + c.column; };
  const clip = (s, n) => (s = String(s == null ? "" : s), s.length > n ? s.slice(0, n - 1) + "…" : s);
  const pad = (s, n) => (s.length >= n ? s + " " : s + " ".repeat(n - s.length));
  const stripProj = (s) => String(s).replace(/monorail-sample\./g, "").replace(/_company_dev\./g, ".");

  /* ---------- a tiny styled-text builder: lines of [text, class] segments ---------- */
  function Doc() { this.lines = []; }
  Doc.prototype.line = function (...segs) { this.lines.push(segs.filter(Boolean).map((s) => (typeof s === "string" ? [s, ""] : s))); return this; };
  Doc.prototype.blank = function () { this.lines.push([]); return this; };
  Doc.prototype.text = function () { return this.lines.map((l) => l.map((s) => s[0]).join("").replace(/\s+$/, "")).join("\n"); };
  Doc.prototype.html = function () {
    return this.lines.map((l) => l.map(([t, c]) => (c ? '<span class="' + c + '">' + esc(t) + "</span>" : esc(t))).join("")).join("\n");
  };

  /* ---------- selection ---------- */
  const modelKeys = P.topological_order.filter((k) => P.models[k]);
  const sourceKeys = Object.keys(P.sources).sort();
  const tableSel = $("#table"), colSel = $("#column");
  function optgroups(keys, prefix) {
    const by = {};
    for (const k of keys) (by[Kumo.dataset(k)] = by[Kumo.dataset(k)] || []).push(k);
    return Object.entries(by).map(([ds, ks]) => el("optgroup", { label: prefix + ds }, ks.map((k) => el("option", { value: k }, Kumo.table(k)))));
  }
  tableSel.append(...optgroups(modelKeys, "models · "), ...optgroups(sourceKeys, "sources · "));
  const columnsOf = (k) => (P.models[k] ? P.models[k].output_columns : (P.sources[k] && P.sources[k].columns) || []);
  function fillColumns(k, want) {
    colSel.textContent = "";
    for (const c of columnsOf(k)) colSel.append(el("option", { value: c }, c));
    if (want && columnsOf(k).includes(want)) colSel.value = want;
  }
  let format = "text";
  const DEFAULT = "monorail-sample.finance_reporting_company_dev.budget_variance";
  let initTable = DEFAULT, initCol = "total_actual_cost_usd";
  try {
    const h = decodeURIComponent(location.hash.slice(1));
    if (h) { const c = splitCol(h); if (P.models[c.table] || P.sources[c.table]) { initTable = c.table; initCol = c.column; } }
  } catch (e) { /* ignore a bad hash */ }
  tableSel.value = initTable;
  fillColumns(initTable, initCol);
  tableSel.addEventListener("change", () => { fillColumns(tableSel.value); render(); });
  colSel.addEventListener("change", render);
  for (const [id, f] of [["#f-text", "text"], ["#f-md", "md"]]) {
    $(id).addEventListener("click", () => { format = f; $("#f-text").setAttribute("aria-pressed", f === "text"); $("#f-md").setAttribute("aria-pressed", f === "md"); render(); });
  }
  $("#hint").textContent = modelKeys.length + " models · " + sourceKeys.length + " sources";

  const plain = {};
  document.querySelectorAll(".copy").forEach((b) => b.addEventListener("click", () => copy(plain[b.dataset.copy] || "", b)));
  function copy(text, btn) {
    const done = () => { btn.textContent = "Copied"; btn.classList.add("done"); setTimeout(() => { btn.textContent = "Copy"; btn.classList.remove("done"); }, 1400); };
    const fallback = () => {
      const ta = el("textarea", { style: "position:fixed;left:-9999px;top:0", "aria-hidden": "true" });
      ta.value = text; document.body.append(ta); ta.select();
      try { document.execCommand("copy"); done(); } catch (e) { btn.textContent = "Select and copy"; }
      ta.remove();
    };
    if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(text).then(done, fallback);
    else fallback();
  }

  /* ---------- describe_table ---------- */
  function grainLine(d) {
    if (d.grain && d.grain.length) return d.grain.join(", ") + "  (" + (d.grain_status || "") + (d.grain_origin ? ", " + d.grain_origin : "") + ")";
    const u = (d.unknown || []).find((x) => x.what === "grain" || /grain/.test(x.what));
    return (d.grain_status || "unknown") + (u ? " · " + u.reason : "");
  }
  const asList = (v) => (Array.isArray(v) ? v : v ? [v] : []);
  function parseColumns(d, k) {
    const lines = asList(d.columns);
    if (lines.length) return lines.map((l) => { const i = l.indexOf(" = "); return i < 0 ? [l, ""] : [l.slice(0, i), l.slice(i + 3)]; });
    return (columnsOf(k) || []).map((c) => [c, P.sources[k] ? "(declared; no type)" : ""]);
  }

  function describeText(k, col) {
    const d = T.describe[k] || {};
    const doc = new Doc();
    const kind = d.kind || (P.sources[k] ? "source" : P.models[k].kind);
    doc.line(["━━ ", "d"], [Kumo.table(k), "h"], [" ━━ ", "d"], [kind + " · " + Kumo.dataset(k), "d"]);
    if (d.file) doc.line(["   " + d.file, "d"]);
    doc.blank().line([d.answer || "", "b"]).blank();
    const kv = (key, vals) => { vals = asList(vals); if (!vals.length) return; vals.forEach((v, i) => doc.line([i ? pad("", 12) : pad(key, 12), "d"], v)); };
    kv("role", d.role || (T.roles[k] ? T.roles[k].role + " (" + T.roles[k].confidence + " confidence)" : null));
    if (P.models[k]) kv("grain", grainLine(d));
    kv("tags", asList(d.tags).join(", ") || null);
    kv("reads", asList(d.reads).map(sh));
    kv("read by", asList(d.read_by).map(sh));
    kv("filters", asList(d.own_filters).map((f) => (typeof f === "string" ? f : f.condition || JSON.stringify(f))));
    const cols = parseColumns(d, k);
    const unused = new Set(asList(d.unused_columns));
    doc.blank().line(["COLUMNS", "h"], [" (" + cols.length + ")", "d"]);
    if (!asList(d.columns).length && P.sources[k]) doc.line(["  describe_table: no columns known (no schema). Declared names:", "d"]);
    const w = Math.min(30, Math.max(...cols.map((c) => c[0].length), 8) + 2);
    for (const [name, meaning] of cols) {
      const sel = name === col;
      doc.line([sel ? "› " : "  ", sel ? "h" : "d"], [pad(name, w), sel ? "h u" : "b"], [stripProj(meaning), "d"], unused.has(name) ? ["  · unused", "d"] : null);
    }
    if (d.definition_conflicts) doc.blank().line(["CONFLICTS ", "h"], [d.definition_conflicts, ""]);
    if (asList(d.unknown).length) {
      doc.blank().line(["UNKNOWN", "h"]);
      for (const u of d.unknown) doc.line(["  • ", "d"], [u.what, "b"], [" · " + u.reason, "d"]);
    }
    return doc;
  }
  function describeMd(k, col) {
    const d = T.describe[k] || {};
    const kind = d.kind || (P.sources[k] ? "source" : P.models[k].kind);
    const out = ["## `" + sh(k) + "` (" + kind + ")", ""];
    if (d.answer) out.push("> " + d.answer, "");
    const rows = [];
    if (d.file) rows.push(["File", "`" + d.file + "`"]);
    if (d.role) rows.push(["Role", d.role]);
    if (P.models[k]) rows.push(["Grain", grainLine(d)]);
    if (asList(d.tags).length) rows.push(["Tags", asList(d.tags).join(", ")]);
    if (asList(d.reads).length) rows.push(["Reads", asList(d.reads).map((x) => "`" + sh(x) + "`").join(", ")]);
    if (asList(d.read_by).length) rows.push(["Read by", asList(d.read_by).map((x) => "`" + sh(x) + "`").join(", ")]);
    if (rows.length) { out.push("| | |", "| --- | --- |"); for (const r of rows) out.push("| **" + r[0] + "** | " + r[1].replace(/\|/g, "\\|") + " |"); out.push(""); }
    const cols = parseColumns(d, k);
    const unused = new Set(asList(d.unused_columns));
    out.push("### Columns (" + cols.length + ")", "", "| Column | Meaning | |", "| --- | --- | --- |");
    for (const [name, meaning] of cols) out.push("| " + (name === col ? "**`" + name + "`**" : "`" + name + "`") + " | " + (meaning ? "`" + stripProj(meaning).replace(/\|/g, "\\|") + "`" : "") + " | " + (unused.has(name) ? "unused" : "") + " |");
    if (d.definition_conflicts) out.push("", "**Definition conflicts:** " + d.definition_conflicts);
    if (asList(d.unknown).length) { out.push("", "**Unknown**", ""); for (const u of d.unknown) out.push("- **" + u.what + "**: " + u.reason); }
    return out.join("\n");
  }

  /* ---------- trace tree ---------- */
  function buildTree(key) {
    const tr = TR.pipeline[key];
    if (!tr) return null;
    const hop = {};
    for (const h of tr.hops || []) hop[h.column] = h;
    const expanded = new Set();
    function node(k, depth) {
      const h = hop[k];
      const n = { key: k, hop: h, children: [], repeat: false };
      if (h) {
        if (expanded.has(k) || depth > 14) { n.repeat = true; return n; }
        expanded.add(k);
        const kids = [...new Set((h.sources || []).map((s) => s.node + "." + s.column))];
        n.children = kids.map((c) => node(c, depth + 1));
      }
      return n;
    }
    return { tr, root: node(key, 0) };
  }
  const leafKind = (k) => (P.sources[splitCol(k).table] ? "source" : P.models[splitCol(k).table] ? "model column" : "external");
  const filtersOf = (h) => [...(h.where || []).map((f) => ["where", f]), ...(h.join_on || []).map((f) => ["join", f])];

  function traceText(key) {
    const doc = new Doc();
    const t = buildTree(key);
    if (!t) {
      const c = splitCol(key);
      const ic = I.columns[key];
      const readers = ic && ic.drop_column ? ic.drop_column.affected.length : 0;
      doc.line([shCol(key), "h"], ["  ◆ declared source column", "d"]).blank()
        .line("A source column has no upstream inside the project: it is where lineage starts.")
        .line(["It feeds " + readers + " model" + (readers === 1 ? "" : "s") + (readers ? ": " + ic.drop_column.affected.map((a) => sh(a.model)).join(", ") : "") + ".", "d"]);
      if (!P.sources[c.table]) doc.line(["No trace was exported for this column.", "d"]);
      return { doc, md: "### Trace: `" + shCol(key) + "`\n\nA declared source column: lineage starts here. Read by " + readers + " model(s).", tree: null };
    }
    const mcp = TR.mcp[key];
    if (mcp && mcp.answer) doc.line([mcp.answer, "b"]).blank();
    const md = ["### Trace: `" + shCol(key) + "`", ""];
    if (mcp && mcp.answer) md.push("> " + mcp.answer, "");
    function walk(n, prefix, last, isRoot) {
      const branch = isRoot ? "" : last ? "└─ " : "├─ ";
      const h = n.hop;
      const label = shCol(n.key);
      const segs = [[prefix + branch, "d"], [label, isRoot ? "h" : h ? "b" : ""]];
      if (h) segs.push(["  [" + h.transform + "]", "d"]);
      else segs.push(["  ◆ " + leafKind(n.key), "d"]);
      if (n.repeat) segs.push(["  ↑ traced above", "d"]);
      doc.line(...segs);
      const childPrefix = prefix + (isRoot ? "" : last ? "   " : "│  ");
      const detail = childPrefix + (n.children.length ? "│  " : "   ");
      if (h && !n.repeat) {
        if (h.expression && h.transform !== "passthrough") doc.line([detail, "d"], ["= " + clip(h.expression, 96), ""]);
        if (h.aggregation_keys && h.aggregation_keys.length) doc.line([detail, "d"], ["group by " + h.aggregation_keys.join(", "), "d"]);
        for (const [kind, f] of filtersOf(h)) doc.line([detail, "d"], [kind + (f.effect === "matches_only" ? " (outer)" : "") + ": " + clip(f.condition, 90), "d"]);
      }
      n.children.forEach((c, i) => walk(c, childPrefix, i === n.children.length - 1, false));
    }
    walk(t.root, "", true, true);
    function walkMd(n, depth) {
      const h = n.hop;
      let line = "  ".repeat(depth) + "- " + (h ? "**`" + shCol(n.key) + "`** · " + h.transform : "`" + shCol(n.key) + "` (" + leafKind(n.key) + ")");
      if (h && h.expression && h.transform !== "passthrough") line += " · `" + clip(h.expression, 80).replace(/`/g, "'") + "`";
      if (n.repeat) line += " (traced above)";
      md.push(line);
      if (h && !n.repeat) for (const [kind, f] of filtersOf(h)) md.push("  ".repeat(depth + 1) + "- _" + kind + (f.effect === "matches_only" ? " (outer)" : "") + ":_ `" + clip(f.condition, 80) + "`");
      n.children.forEach((c) => walkMd(c, depth + 1));
    }
    walkMd(t.root, 0);
    const srcs = (t.tr.sources || []).map((s) => s.node + "." + s.column);
    doc.blank().line(["SOURCE COLUMNS", "h"], [" (" + srcs.length + ")", "d"]);
    for (const s of srcs) doc.line(["  ◆ ", "d"], shCol(s));
    if ((t.tr.unknown || []).length) { doc.blank().line(["UNKNOWN", "h"]); for (const u of t.tr.unknown) doc.line(["  • " + (typeof u === "string" ? u : JSON.stringify(u)), "d"]); }
    md.push("", "**Source columns (" + srcs.length + "):** " + srcs.map((s) => "`" + shCol(s) + "`").join(", "));
    if (!t.tr.complete) md.push("", "_The trace is incomplete: some upstream columns are unknown._");
    return { doc, md: md.join("\n"), tree: t };
  }

  /* ---------- mermaid + svg from the tree ---------- */
  function graphOf(tree) {
    const nodes = new Map(); // key -> {key, depth, order, transform}
    const edges = [];
    let order = 0;
    (function visit(n, depth) {
      const cur = nodes.get(n.key);
      if (!cur) nodes.set(n.key, { key: n.key, depth, order: order++, transform: n.hop ? n.hop.transform : null });
      else cur.depth = Math.max(cur.depth, depth);
      for (const c of n.children) { edges.push([c.key, n.key]); visit(c, depth + 1); }
    })(tree.root, 0);
    // relax depths so every edge points from a deeper layer to a shallower one
    for (let i = 0; i < nodes.size; i++) for (const [a, b] of edges) { const na = nodes.get(a), nb = nodes.get(b); if (na.depth <= nb.depth) na.depth = nb.depth + 1; }
    const uniq = [...new Set(edges.map((e) => e.join("→")))].map((s) => s.split("→"));
    return { nodes: [...nodes.values()], edges: uniq };
  }
  function mermaid(g) {
    const id = new Map(g.nodes.map((n, i) => [n.key, "n" + i]));
    const q = (s) => String(s).replace(/"/g, "#quot;");
    const lines = ["flowchart LR"];
    for (const n of g.nodes) {
      const c = splitCol(n.key);
      lines.push("  " + id.get(n.key) + '["' + q(sh(c.table)) + "<br/><b>" + q(c.column) + "</b>" + (n.transform ? "<br/><i>" + n.transform + "</i>" : "") + '"]');
    }
    for (const [a, b] of g.edges) lines.push("  " + id.get(a) + " --> " + id.get(b));
    const srcIds = g.nodes.filter((n) => !n.transform).map((n) => id.get(n.key));
    if (srcIds.length) lines.push("  classDef src stroke-dasharray: 4 3", "  class " + srcIds.join(",") + " src");
    return lines.join("\n");
  }
  function drawFlow(g) {
    const host = $("#flow");
    host.textContent = "";
    const maxD = Math.max(...g.nodes.map((n) => n.depth));
    const layers = [];
    for (const n of g.nodes) (layers[n.depth] = layers[n.depth] || []).push(n);
    layers.forEach((l) => l && l.sort((a, b) => a.order - b.order));
    const longest = Math.max(...g.nodes.map((n) => Math.max(sh(splitCol(n.key).table).length * 6.4, splitCol(n.key).column.length * 7.2)));
    const BW = Math.min(250, Math.max(150, longest + 26)), BH = 44, GX = 54, GY = 12;
    const maxRows = Math.max(...layers.map((l) => (l ? l.length : 0)));
    const W = (maxD + 1) * BW + maxD * GX + 4, H = maxRows * (BH + GY) - GY + 4;
    const pos = new Map();
    layers.forEach((l, d) => {
      if (!l) return;
      const x = (maxD - d) * (BW + GX) + 2;
      const off = ((maxRows - l.length) * (BH + GY)) / 2;
      l.forEach((n, i) => pos.set(n.key, { x, y: off + i * (BH + GY) + 2 }));
    });
    const s = svg("svg", { width: W, height: H, viewBox: "0 0 " + W + " " + H, role: "img", "aria-label": "Lineage flowchart of " + g.nodes.length + " columns" });
    for (const [a, b] of g.edges) {
      const pa = pos.get(a), pb = pos.get(b);
      const x1 = pa.x + BW, y1 = pa.y + BH / 2, x2 = pb.x, y2 = pb.y + BH / 2, mx = (x1 + x2) / 2;
      s.append(svg("path", { d: "M" + x1 + " " + y1 + " C" + mx + " " + y1 + " " + mx + " " + y2 + " " + (x2 - 4) + " " + y2, fill: "none", stroke: "var(--ink-3)", "stroke-width": 1.3, "stroke-opacity": 0.7 }));
      s.append(svg("path", { d: "M" + (x2 - 6) + " " + (y2 - 3.5) + " L" + x2 + " " + y2 + " L" + (x2 - 6) + " " + (y2 + 3.5) + "Z", fill: "var(--ink-3)" }));
    }
    const fit = (str, px, cw) => (str.length * cw > px ? str.slice(0, Math.max(3, Math.floor(px / cw) - 1)) + "…" : str);
    for (const n of g.nodes) {
      const p = pos.get(n.key), c = splitCol(n.key), color = Kumo.datasetColor(c.table);
      const g2 = svg("g", null,
        svg("title", null, sh(c.table) + "." + c.column + (n.transform ? " (" + n.transform + ")" : " (declared source)")),
        svg("rect", { x: p.x, y: p.y, width: BW, height: BH, rx: 6, fill: "var(--panel)", stroke: color, "stroke-width": 1.5, "stroke-dasharray": n.transform ? null : "4 3" }),
        n.transform ? svg("rect", { x: p.x + 1, y: p.y + 1, width: 4, height: BH - 2, rx: 2, fill: Kumo.transformColor(n.transform) }) : null,
        svg("text", { x: p.x + 12, y: p.y + 17, "font-size": 11, fill: "var(--ink-3)" }, fit(sh(c.table), BW - 20, 6.2)),
        svg("text", { x: p.x + 12, y: p.y + 34, "font-size": 12.5, "font-weight": 600, fill: "var(--ink)", class: "mono" }, fit(c.column, BW - 20, 7.4)));
      s.append(g2);
    }
    host.append(s);
    const lg = $("#flow-legend");
    lg.textContent = "";
    const ds = [...new Set(g.nodes.map((n) => Kumo.dataset(splitCol(n.key).table)))];
    for (const d of ds) lg.append(el("span", null, el("i", { style: "background:" + Kumo.datasetColor(d) }), d));
    const trs = [...new Set(g.nodes.map((n) => n.transform).filter(Boolean))];
    for (const t of trs) lg.append(el("span", null, el("i", { style: "background:" + Kumo.transformColor(t) + ";width:4px" }), t));
    lg.append(el("span", { class: "faint" }, "dashed = declared source"));
  }

  /* ---------- impact ---------- */
  const SEV = { breaks: "breaks", changes_values: "changes values", may_change_behavior: "may change behavior", breaks_indirectly: "breaks indirectly" };
  function tally(aff) {
    const c = {};
    for (const a of aff) c[a.severity || a.effect] = (c[a.severity || a.effect] || 0) + 1;
    return Object.entries(c).map(([k, n]) => n + " " + (SEV[k] || k)).join(" · ");
  }
  function impactReport(k, col) {
    const key = k + "." + col;
    const ic = I.columns[key] || {};
    const doc = new Doc();
    const md = ["### Impact: `" + shCol(key) + "`", ""];
    doc.line(["IMPACT ", "h"], [shCol(key), "b"]).blank();
    const sections = [["drop_column", "Drop the column"], ["change_expression", "Change its expression"]];
    let any = false;
    const rows = [];
    for (const [f, title] of sections) {
      const ch = ic[f];
      if (!ch) continue;
      any = true;
      doc.line([pad(title, 26), "h"], [ch.affected.length + " model" + (ch.affected.length === 1 ? "" : "s") + (ch.affected.length ? " · " + tally(ch.affected) : ""), "d"]);
      const w = Math.max(16, ...ch.affected.map((a) => sh(a.model).length + 2));
      for (const a of ch.affected) {
        doc.line(["  ", ""], [pad(SEV[a.severity] || a.severity, 19), a.severity === "breaks" ? "b" : ""], pad(sh(a.model), w), ["d" + a.distance + "  via " + a.via, "d"]);
        if (a.reasons && a.reasons[0]) doc.line(["  " + pad("", 19) + clip(stripProj(a.reasons[0]), 110), "d"]);
        rows.push([title, sh(a.model), SEV[a.severity] || a.severity, a.distance, a.via, stripProj((a.reasons || [])[0] || "")]);
      }
      if (!ch.affected.length) doc.line(["  nothing in the project reads it this way", "d"]);
      doc.blank();
    }
    if (!any) {
      doc.line(["Nothing in the project reads this column: no column-level impact.", "b"]).blank();
      md.push("Nothing in the project reads this column, so dropping or changing it affects no model in the project.", "");
    }
    const tm = I.mcp[k];
    if (tm) {
      doc.line([pad("Drop the table", 26), "h"], [tm.answer || "", "d"]);
      const w = Math.max(16, ...(tm.affected || []).map((a) => sh(a.model).length + 2));
      for (const a of (tm.affected || []).slice(0, 14)) doc.line(["  ", ""], [pad(a.effect, 19), a.effect === "breaks" ? "b" : ""], pad(sh(a.model), w), ["d" + a.depth + "  via " + a.via, "d"]);
      if ((tm.affected || []).length > 14) doc.line(["  … " + (tm.affected.length - 14) + " more", "d"]);
    }
    const note = (ic.drop_column || ic.change_expression || I.tables[k] || {}).safe_to_delete_note;
    if (note) doc.blank().line(["safe to delete: ", "d"], [String((ic.drop_column || I.tables[k] || {}).safe_to_delete || "unknown"), "b"], [" · " + note, "d"]);
    if (rows.length) {
      md.push("| Change | Model | Effect | Distance | Via | Why |", "| --- | --- | --- | ---: | --- | --- |");
      for (const r of rows) md.push("| " + r.map((x, i) => (i === 1 ? "`" + x + "`" : String(x).replace(/\|/g, "\\|"))).join(" | ") + " |");
      md.push("");
    }
    if (tm) {
      md.push("**Drop the table `" + sh(k) + "`:** " + tm.answer, "");
      for (const a of tm.affected || []) md.push("- `" + sh(a.model) + "`: " + a.effect + " (depth " + a.depth + ")");
    }
    if (note) md.push("", "_" + note + "_");
    return { doc, md: md.join("\n") };
  }

  /* ---------- markdown highlighting ---------- */
  function mdHtml(s) {
    let inFence = false;
    return s.split("\n").map((line) => {
      if (/^```/.test(line)) { inFence = !inFence; return '<span class="mf">' + esc(line) + "</span>"; }
      if (inFence) return '<span class="mc">' + esc(line) + "</span>";
      if (/^#{1,6} /.test(line)) return '<span class="mh">' + esc(line) + "</span>";
      if (/^\|/.test(line)) return '<span class="mt">' + esc(line).replace(/`([^`]*)`/g, '<span class="mc">`$1`</span>') + "</span>";
      return esc(line).replace(/`([^`]*)`/g, '<span class="mc">`$1`</span>').replace(/\*\*([^*]+)\*\*/g, '<span class="mb">**$1**</span>');
    }).join("\n");
  }

  function termBlock(title, doc) {
    return [el("div", { class: "term-head", "aria-hidden": "true" }, el("i"), el("i"), el("i"), el("span", null, title)),
      el("pre", { class: "term", tabindex: "0", html: doc.html() })];
  }

  /* ---------- render ---------- */
  function render() {
    const k = tableSel.value, col = colSel.value;
    const key = k + "." + col;
    try { history.replaceState(null, "", "#" + encodeURIComponent(key)); } catch (e) { /* file:// may refuse */ }
    const d = describeText(k, col);
    const t = traceText(key);
    const im = impactReport(k, col);
    const g = t.tree ? graphOf(t.tree) : null;
    const mm = g ? mermaid(g) : "";
    const descMd = describeMd(k, col);
    const traceMd = t.md + (mm ? "\n\n```mermaid\n" + mm + "\n```" : "");
    const hostD = $("#r-desc"), hostT = $("#r-trace"), hostI = $("#r-impact");
    for (const h of [hostD, hostT, hostI]) h.textContent = "";
    if (format === "text") {
      plain.desc = d.text(); plain.trace = t.doc.text(); plain.impact = im.doc.text();
      hostD.append(...termBlock("kumosql describe_table " + sh(k), d));
      hostT.append(...termBlock("kumosql trace_column " + shCol(key), t.doc));
      hostI.append(...termBlock("kumosql impact " + shCol(key), im.doc));
    } else {
      plain.desc = descMd; plain.trace = traceMd; plain.impact = im.md;
      hostD.append(el("pre", { class: "md", tabindex: "0", html: mdHtml(descMd) }));
      hostT.append(el("pre", { class: "md", tabindex: "0", html: mdHtml(traceMd) }));
      hostI.append(el("pre", { class: "md", tabindex: "0", html: mdHtml(im.md) }));
    }
    plain.mermaid = mm;
    const pair = $("#mermaid");
    pair.hidden = !(format === "md" && g);
    if (!pair.hidden) { $("#mm-src").innerHTML = mdHtml("```mermaid\n" + mm + "\n```"); drawFlow(g); }
  }
  render();
})();
