/* Example 19: Join graph. */
(function () {
  "use strict";
  const Ku = window.Kumo, K = window.KUMO, P = K.project, L = K.lineage, TR = K.traces, TK = window.TK;
  const el = Ku.el, S = Ku.svg, esc = Ku.esc;
  const FX = { limits_rows: "limits", matches_only: "matches" };

  /* ---- traced-column counts per join (traces.pipeline hops' join_on) ---- */
  const traced = {};
  for (const tr of Object.values(TR.pipeline)) for (const h of tr.hops || []) for (const j of h.join_on || []) {
    for (const id of [h.model + "|" + j.scope + "|" + j.condition, h.model + "|" + j.condition]) (traced[id] = traced[id] || new Set()).add(h.column);
  }

  /* ---- resolve each join row into participants and key pairs ---- */
  const ownersOf = (r, c) => {
    const listed = [...new Set(r.columns.filter((x) => x.column === c).map((x) => x.table))];
    const conf = listed.filter((t) => TK.hasColumn(t, c));
    return { conf, listed };
  };
  function resolve(model, r) {
    const cond = TK.sqlText(r.condition);
    const using = /^USING\s*\(([^)]*)\)/i.exec(cond);
    const out = { model, row: r, cond, effect: r.effect, tables: [], pairs: [], keys: [], extra: [], inferred: false, self: false };
    if (using) {
      const keys = using[1].split(",").map((s) => s.trim()).filter(Boolean);
      out.keys = keys;
      const listed = [...new Set(r.columns.map((x) => x.table))];
      let parts = listed.filter((t) => keys.every((k) => TK.hasColumn(t, k)));
      if (parts.length < 2) { parts = listed.filter((t) => keys.some((k) => TK.hasColumn(t, k))); out.inferred = true; }
      if (parts.length < 2) { parts = listed; out.inferred = true; }
      out.tables = parts;
      out.label = keys.join(", ");
    } else {
      const alias = {};
      const eqs = [];
      for (const part of cond.split(/\s+AND\s+/i)) {
        const sides = part.split(/\s*=\s*/);
        const refs = sides.map((s) => /([A-Za-z_]\w*)\.([A-Za-z_]\w*)/.exec(s));
        if (sides.length === 2 && refs[0] && refs[1]) eqs.push({ part, a: { al: refs[0][1], c: refs[0][2] }, b: { al: refs[1][1], c: refs[1][2] } });
        else out.extra.push(part);
      }
      // pass 1: aliases whose column has exactly one owner
      for (let pass = 0; pass < 3; pass++) for (const e of eqs) for (const s of [e.a, e.b]) {
        if (alias[s.al]) continue;
        const o = ownersOf(r, s.c);
        const all = o.conf.length ? o.conf : o.listed;
        const free = all.filter((t) => !Object.values(alias).includes(t));
        if (free.length === 1 || (pass === 2 && free.length)) alias[s.al] = free[0];
        else if (pass === 2 && all.length) alias[s.al] = all[0];
      }
      for (const e of eqs) {
        const ta = alias[e.a.al], tb = alias[e.b.al];
        if (!ta || !tb) out.inferred = true;
        if (ta && !TK.hasColumn(ta, e.a.c)) out.inferred = true;
        if (tb && !TK.hasColumn(tb, e.b.c)) out.inferred = true;
        out.pairs.push({ a: { t: ta, c: e.a.c }, b: { t: tb, c: e.b.c } });
      }
      out.tables = [...new Set(out.pairs.flatMap((p) => [p.a.t, p.b.t]).filter(Boolean))];
      out.label = out.pairs.map((p) => (p.a.c === p.b.c ? p.a.c : p.a.c + " = " + p.b.c)).join(", ");
      out.keys = [...new Set(out.pairs.flatMap((p) => [p.a.c, p.b.c]))];
    }
    if (out.tables.length < 2) out.self = true;
    const ids = [model + "|" + r.scope + "|" + r.condition, model + "|" + r.condition];
    out.traced = (traced[ids[0]] || traced[ids[1]] || new Set()).size;
    return out;
  }
  const joins = [];
  for (const [m, v] of Object.entries(L.model_filters)) for (const r of v.rows || []) if (r.kind === "join") joins.push(resolve(m, r));

  /* ---- graph model ---- */
  const tableSet = new Set();
  const links = new Map(); // pair+effect -> link
  const hubs = [];
  joins.forEach((j, i) => {
    j.id = i;
    if (j.self) { j.tables.forEach((t) => tableSet.add(t)); if (!j.tables.length) { const t = j.row.columns[0] && j.row.columns[0].table; if (t) { j.tables = [t]; tableSet.add(t); } } return; }
    j.tables.forEach((t) => tableSet.add(t));
    if (j.tables.length === 2) {
      const [a, b] = j.tables.slice().sort();
      const key = a + "|" + b + "|" + j.effect;
      if (!links.has(key)) links.set(key, { a, b, effect: j.effect, joins: [] });
      links.get(key).joins.push(j);
    } else hubs.push({ id: "hub" + i, join: j });
  });
  const tables = [...tableSet].sort();

  /* ---- stats + legend ---- */
  const stat = (v, k, small) => el("div", { class: "stat" }, el("div", { class: "v", html: esc(v) + (small ? "<small>" + esc(small) + "</small>" : "") }), el("div", { class: "k", text: k }));
  const nInner = joins.filter((j) => j.effect === "limits_rows").length;
  document.getElementById("stats").append(
    stat(joins.length, "join conditions", "in " + new Set(joins.map((j) => j.model)).size + " models"),
    stat(tables.length, "tables that take part"),
    stat(nInner, "inner joins (limit rows)"),
    stat(joins.length - nInner, "outer joins (keep rows)"),
    stat(new Set([...links.values()].map((l) => l.a + "|" + l.b)).size, "distinct table pairs", hubs.length + " multi-table joins"),
  );
  const legend = document.getElementById("legend");
  legend.append(
    el("span", { class: "sw" }, el("span", { class: "line", style: "border-color:var(--fx-limits)" }), "inner: limits rows"),
    el("span", { class: "sw" }, el("span", { class: "line dash", style: "border-color:var(--fx-matches)" }), "outer: matches only"),
    el("span", { class: "sw" }, el("span", { style: "display:inline-block;width:12px;height:12px;border-radius:50%;border:1.4px solid var(--ink-3)" }), "join among 3+ tables"),
    el("span", { class: "sw" }, el("b", { text: "Bold" }), "model, regular source"),
  );

  /* ---- force layout (deterministic), one simulation per connected group, then shelf-packed ---- */
  let seed = 7;
  const rand = () => { seed = (seed * 1664525 + 1013904223) % 4294967296; return seed / 4294967296; };
  const N = {};
  const FONT_T = "12px system-ui, sans-serif", FONT_D = "10px system-ui, sans-serif";
  for (const t of tables) {
    const label = Ku.table(t), ds = Ku.dataset(t);
    const w = Math.ceil(Math.max(TK.textWidth(label, (P.models[t] ? "600 " : "400 ") + FONT_T), TK.textWidth(ds, FONT_D))) + 22;
    N[t] = { id: t, label, ds, w, h: 34, x: 0, y: 0, vx: 0, vy: 0, kind: "table" };
  }
  for (const h of hubs) N[h.id] = { id: h.id, w: 18, h: 18, x: 0, y: 0, vx: 0, vy: 0, kind: "hub", hub: h };
  const springs = [];
  for (const l of links.values()) springs.push({ a: l.a, b: l.b, len: 120 + (N[l.a].w + N[l.b].w) / 2 });
  for (const h of hubs) for (const t of h.join.tables) springs.push({ a: h.id, b: t, len: 70 + N[t].w / 2 });
  const ids = Object.keys(N);
  // connected groups
  const parent = Object.fromEntries(ids.map((i) => [i, i]));
  const find = (x) => (parent[x] === x ? x : (parent[x] = find(parent[x])));
  for (const s of springs) parent[find(s.a)] = find(s.b);
  const comps = {};
  for (const id of ids) (comps[find(id)] = comps[find(id)] || []).push(id);
  const groups = Object.values(comps).sort((a, b) => b.length - a.length || a[0].localeCompare(b[0]));
  function simulate(gids) {
    const gs = new Set(gids);
    const sp = springs.filter((s) => gs.has(s.a));
    const R = 40 + Math.sqrt(gids.length) * 60;
    const order = gids.map((id) => [id, rand()]).sort((p, q) => p[1] - q[1]).map((p) => p[0]);
    order.forEach((id, i) => { const a = (i / gids.length) * Math.PI * 2; N[id].x = Math.cos(a) * R + rand() * 10; N[id].y = Math.sin(a) * R * 0.7 + rand() * 10; });
    const iters = 500;
    for (let it = 0; it < iters; it++) {
      const temp = 1 - it / iters;
      for (let i = 0; i < gids.length; i++) for (let j = i + 1; j < gids.length; j++) {
        const a = N[gids[i]], b = N[gids[j]];
        let dx = a.x - b.x, dy = (a.y - b.y) * 1.6;
        let d2 = dx * dx + dy * dy; if (d2 < 1) { dx = rand() - 0.5; dy = rand() - 0.5; d2 = 1; }
        const d = Math.sqrt(d2), f = 14000 / d2;
        a.vx += (dx / d) * f; a.vy += (dy / d) * f; b.vx -= (dx / d) * f; b.vy -= (dy / d) * f;
      }
      for (const s of sp) {
        const a = N[s.a], b = N[s.b];
        const dx = b.x - a.x, dy = b.y - a.y, d = Math.max(1, Math.hypot(dx, dy));
        const f = (d - s.len) * 0.07;
        a.vx += (dx / d) * f; a.vy += (dy / d) * f; b.vx -= (dx / d) * f; b.vy -= (dy / d) * f;
      }
      for (const id of gids) {
        const n = N[id];
        n.vx -= n.x * 0.01; n.vy -= n.y * 0.02;
        const v = Math.hypot(n.vx, n.vy), max = 30 * temp + 1;
        if (v > max) { n.vx *= max / v; n.vy *= max / v; }
        n.x += n.vx; n.y += n.vy; n.vx *= 0.5; n.vy *= 0.5;
      }
    }
    for (let it = 0; it < 400; it++) {
      let moved = false;
      for (let i = 0; i < gids.length; i++) for (let j = i + 1; j < gids.length; j++) {
        const a = N[gids[i]], b = N[gids[j]];
        const ox = (a.w + b.w) / 2 + 30 - Math.abs(a.x - b.x);
        const oy = (a.h + b.h) / 2 + 30 - Math.abs(a.y - b.y);
        if (ox > 0 && oy > 0) {
          moved = true;
          if (ox / (a.w + b.w) < oy / (a.h + b.h)) { const s = ((a.x < b.x ? -1 : 1) * ox) / 2; a.x += s; b.x -= s; }
          else { const s = ((a.y < b.y ? -1 : 1) * oy) / 2; a.y += s; b.y -= s; }
        }
      }
      if (!moved) break;
    }
    let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
    for (const id of gids) { const n = N[id]; x0 = Math.min(x0, n.x - n.w / 2); x1 = Math.max(x1, n.x + n.w / 2); y0 = Math.min(y0, n.y - n.h / 2 - (n.kind === "hub" ? 14 : 0)); y1 = Math.max(y1, n.y + n.h / 2); }
    return { gids, x0, y0, w: x1 - x0, h: y1 - y0 };
  }
  function segHitsBox(x1, y1, x2, y2, n) {
    const x0 = n.x - n.w / 2 - 4, x3 = n.x + n.w / 2 + 4, y0 = n.y - n.h / 2 - 4, y3 = n.y + n.h / 2 + 4;
    for (let t = 0.08; t < 0.92; t += 0.04) { const x = x1 + (x2 - x1) * t, y = y1 + (y2 - y1) * t; if (x > x0 && x < x3 && y > y0 && y < y3) return true; }
    return false;
  }
  function cross(a, b, c, d) {
    const o = (p, q, r) => Math.sign((q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x));
    return o(a, b, c) * o(a, b, d) < 0 && o(c, d, a) * o(c, d, b) < 0;
  }
  function score(gids) {
    const gs = new Set(gids);
    const sp = springs.filter((x) => gs.has(x.a));
    let sc = 0;
    for (let i = 0; i < sp.length; i++) {
      const A = N[sp[i].a], B = N[sp[i].b];
      for (let j = i + 1; j < sp.length; j++) {
        const C = N[sp[j].a], D = N[sp[j].b];
        if (A === C || A === D || B === C || B === D) continue;
        if (cross(A, B, C, D)) sc += 1;
      }
      for (const id of gids) { const n = N[id]; if (n === A || n === B) continue; if (segHitsBox(A.x, A.y, B.x, B.y, n)) sc += 3; }
    }
    return sc;
  }
  const boxes = groups.map((gids) => {
    if (gids.length <= 3) return simulate(gids);
    let best = null;
    for (let tryN = 0; tryN < 8; tryN++) {
      seed = 7 + tryN * 7919;
      const b = simulate(gids);
      const sc = score(gids);
      if (!best || sc < best.sc) best = { sc, b, pos: gids.map((id) => [N[id].x, N[id].y]) };
    }
    gids.forEach((id, i) => { N[id].x = best.pos[i][0]; N[id].y = best.pos[i][1]; });
    return best.b;
  });
  const TARGET = Math.max(1150, ...boxes.map((b) => b.w));
  const GAP = 40, PAD = 24;
  let cx = PAD, cy = PAD, rowH = 0, VW = 0;
  for (const b of boxes) {
    if (cx > PAD && cx + b.w > TARGET + PAD) { cx = PAD; cy += rowH + GAP; rowH = 0; }
    for (const id of b.gids) { N[id].x += cx - b.x0; N[id].y += cy - b.y0; }
    cx += b.w + GAP; rowH = Math.max(rowH, b.h); VW = Math.max(VW, cx - GAP + PAD);
  }
  const VH = cy + rowH + PAD;

  /* ---- draw ---- */
  const svg = S("svg", { class: "jg-svg", viewBox: "0 0 " + VW + " " + VH, role: "group", "aria-label": "Join graph: tables joined on keys" });
  const gL = S("g"), gLab = S("g"), gN = S("g");
  svg.append(gL, gN, gLab);
  // boundary point of a box toward another point, so edges meet the box edge
  function edgePoint(n, tx, ty) {
    const dx = tx - n.x, dy = ty - n.y;
    if (n.kind === "hub") { const d = Math.max(1, Math.hypot(dx, dy)); return [n.x + (dx / d) * 9, n.y + (dy / d) * 9]; }
    const sx = Math.abs(dx) > 0 ? (n.w / 2 + 2) / Math.abs(dx) : Infinity, sy = Math.abs(dy) > 0 ? (n.h / 2 + 2) / Math.abs(dy) : Infinity;
    const s = Math.min(sx, sy, 1);
    return [n.x + dx * s, n.y + dy * s];
  }
  const linkEls = [];
  const placedLabels = [];
  const pairCount = {};
  for (const l of links.values()) { const k = l.a + "|" + l.b; pairCount[k] = (pairCount[k] || 0) + 1; }
  const pairSeen = {};
  function drawLink(a, b, effect, width, offset, label, data) {
    const A = N[a], B = N[b];
    const mx = (A.x + B.x) / 2, my = (A.y + B.y) / 2;
    const dx = B.x - A.x, dy = B.y - A.y, d = Math.max(1, Math.hypot(dx, dy));
    const cx = mx + (-dy / d) * offset, cy = my + (dx / d) * offset;
    const p1 = edgePoint(A, cx, cy), p2 = edgePoint(B, cx, cy);
    const path = S("path", { class: "link " + (FX[effect] || "limits"), d: "M" + p1[0] + "," + p1[1] + " Q" + cx + "," + cy + " " + p2[0] + "," + p2[1], "stroke-width": width });
    gL.append(path);
    let lab = null;
    if (label) {
      const lx = 0.25 * p1[0] + 0.5 * cx + 0.25 * p2[0], ly = 0.25 * p1[1] + 0.5 * cy + 0.25 * p2[1];
      const txt = TK.fit(label, 150, 10.5, true);
      const lw = TK.textWidth(txt, "10.5px " + "ui-monospace, Consolas, monospace") + 6;
      const bb = { x0: lx - lw / 2, x1: lx + lw / 2, y0: ly - 7, y1: ly + 7 };
      const hit = placedLabels.some((q) => bb.x0 < q.x1 && bb.x1 > q.x0 && bb.y0 < q.y1 && bb.y1 > q.y0) ||
        Object.values(N).some((n) => n.kind === "table" && bb.x0 < n.x + n.w / 2 && bb.x1 > n.x - n.w / 2 && bb.y0 < n.y + n.h / 2 && bb.y1 > n.y - n.h / 2);
      lab = S("text", { class: "elabel" + (hit ? " culled" : ""), x: lx, y: ly + 3.5, "text-anchor": "middle", text: txt });
      if (!hit) placedLabels.push(bb);
      gLab.append(lab);
    }
    const rec = Object.assign({ path, lab, a, b, effect }, data);
    path.addEventListener("mouseenter", (e) => TK.tip.show(linkTip(rec), e));
    path.addEventListener("mousemove", (e) => TK.tip.move(e));
    path.addEventListener("mouseleave", () => TK.tip.hide());
    linkEls.push(rec);
    return rec;
  }
  function linkTip(rec) {
    const js = rec.joins;
    return "<b>" + esc(Ku.short(rec.a)) + "</b> ⟷ <b>" + esc(Ku.short(rec.b)) + "</b><br>" +
      js.map((j) => "<span class='faint'>in " + esc(Ku.short(j.model)) + ":</span> <code>" + esc(j.cond) + "</code>").join("<br>") +
      "<br><span class='faint'>" + esc(TK.effect(rec.effect).label) + "</span>";
  }
  for (const l of links.values()) {
    const k = l.a + "|" + l.b;
    const idx = (pairSeen[k] = (pairSeen[k] || 0) + 1);
    const off = pairCount[k] > 1 ? (idx === 1 ? -16 : 16) : 0;
    const labels = [...new Set(l.joins.map((j) => j.label))];
    drawLink(l.a, l.b, l.effect, Math.min(1.6 + (new Set(l.joins.map((j) => j.model)).size - 1) * 1.3, 6), off, labels.join(" | "), { joins: l.joins });
  }
  for (const h of hubs) for (const t of h.join.tables) drawLink(h.id, t, h.join.effect, 1.6, 0, null, { joins: [h.join], hub: h.id });

  const nodeEls = {};
  for (const id of ids) {
    const n = N[id];
    if (n.kind === "hub") {
      const g = S("g", { class: "hub", transform: "translate(" + n.x + "," + n.y + ")" });
      g.append(S("circle", { r: 8 }));
      const lab = S("text", { y: -13, "text-anchor": "middle", text: TK.fit(n.hub.join.label, 170, 10, true) });
      g.append(lab);
      g.addEventListener("mouseenter", (e) => TK.tip.show("<b>One join among " + n.hub.join.tables.length + " tables</b><br><span class='faint'>in " + esc(Ku.short(n.hub.join.model)) + ":</span> <code>" + esc(n.hub.join.cond) + "</code><br>" + n.hub.join.tables.map((t) => esc(Ku.short(t))).join(", "), e));
      g.addEventListener("mousemove", (e) => TK.tip.move(e));
      g.addEventListener("mouseleave", () => TK.tip.hide());
      gN.append(g);
      nodeEls[id] = g;
      continue;
    }
    const isModel = !!P.models[id];
    const g = S("g", { class: "tnode" + (isModel ? " model" : ""), transform: "translate(" + (n.x - n.w / 2) + "," + (n.y - n.h / 2) + ")", tabindex: 0, role: "button", "aria-label": n.ds + "." + n.label + ": show join partners" });
    g.append(S("rect", { width: n.w, height: n.h, rx: 5 }), S("rect", { width: 4, height: n.h, rx: 2, style: "fill:" + Ku.datasetColor(id) }));
    g.append(S("text", { x: 12, y: 13, class: "ds", text: n.ds }));
    g.append(S("text", { x: 12, y: 27, text: n.label }));
    g.addEventListener("click", () => select(id));
    g.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(id); } });
    gN.append(g);
    nodeEls[id] = g;
  }
  document.getElementById("graph").append(svg);

  /* ---- filter + selection ---- */
  let fxFilter = null, selected = null;
  const btns = { all: document.getElementById("f-all"), limits_rows: document.getElementById("f-limits"), matches_only: document.getElementById("f-matches") };
  for (const [k, b] of Object.entries(btns)) b.addEventListener("click", () => { fxFilter = k === "all" ? null : k; for (const [k2, b2] of Object.entries(btns)) b2.setAttribute("aria-pressed", String(k2 === k)); apply(); });

  function partnersOf(t) {
    const out = new Map();
    for (const j of joins) {
      if (!j.tables.includes(t)) continue;
      if (fxFilter && j.effect !== fxFilter) continue;
      const others = j.tables.filter((x) => x !== t);
      if (!others.length) { const k = t; if (!out.has(k)) out.set(k, []); out.get(k).push(j); continue; }
      for (const o of others) { if (!out.has(o)) out.set(o, []); out.get(o).push(j); }
    }
    return out;
  }
  function apply() {
    for (const r of linkEls) {
      const vis = !fxFilter || r.effect === fxFilter;
      r.path.style.display = vis ? "" : "none";
      if (r.lab) r.lab.style.display = vis ? "" : "none";
    }
    svg.classList.toggle("dimming", !!selected);
    const hl = new Set();
    if (selected) {
      hl.add(selected);
      for (const r of linkEls) {
        if (fxFilter && r.effect !== fxFilter) continue;
        if (r.a === selected || r.b === selected) { hl.add(r.a); hl.add(r.b); }
      }
      for (const h of hubs) if (hl.has(h.id)) for (const t of h.join.tables) hl.add(t);
    }
    for (const [id, g] of Object.entries(nodeEls)) { g.classList.toggle("hl", hl.has(id)); g.classList.toggle("sel", id === selected); }
    for (const r of linkEls) {
      const on = !!selected && (r.a === selected || r.b === selected || (r.hub && hl.has(r.hub) && (r.a === selected || r.b === selected || hubTouches(r.hub, selected))));
      r.path.classList.toggle("hl", on);
      if (r.lab) r.lab.classList.toggle("hl", on);
    }
    renderSide();
    for (const tr of document.querySelectorAll("#joins tbody tr")) tr.classList.toggle("focus", !!selected && joins[+tr.dataset.j].tables.includes(selected));
  }
  const hubTouches = (hid, t) => { const h = hubs.find((x) => x.id === hid); return h && h.join.tables.includes(t); };
  function select(t) { selected = selected === t ? null : t; apply(); }

  const side = document.getElementById("side");
  function renderSide() {
    side.replaceChildren();
    if (!selected) {
      side.append(el("p", { class: "label", text: "Join partners" }), el("p", { class: "muted", style: "margin-top:6px", text: "Click a table to list the tables it is joined with, the keys, and the models where each join happens." }));
      const top = tables.map((t) => [t, partnersOf(t).size]).sort((a, b) => b[1] - a[1]).slice(0, 6);
      side.append(el("p", { class: "small faint", style: "margin-top:14px", text: "Most connected:" }), el("div", { style: "display:flex;flex-wrap:wrap;gap:6px;margin-top:6px" }, top.map(([t, n]) => el("button", { type: "button", class: "btn", style: "font-size:13px;padding:2px 10px", onclick: () => select(t) }, Ku.short(t) + " · " + n))));
      return;
    }
    const t = selected;
    const parts = partnersOf(t);
    side.append(
      el("p", { class: "eyebrow", html: '<span class="dot" style="background:' + Ku.datasetColor(t) + '"></span> ' + esc(Ku.dataset(t)) + " · " + esc(TK.kindOf(t)) }),
      el("h3", { text: Ku.table(t) }),
      el("p", { class: "small muted", text: parts.size + (parts.size === 1 ? " join partner" : " join partners") + " in " + new Set([...parts.values()].flat().map((j) => j.model)).size + " models" + (fxFilter ? " (" + TK.effect(fxFilter).label + " only)" : "") }),
    );
    const sorted = [...parts.entries()].sort((a, b) => b[1].length - a[1].length);
    for (const [o, js] of sorted) {
      const box = el("div", { class: "partner" });
      const self = o === t;
      box.append(el("div", { class: "ph" }, el("span", { class: "dot", style: "background:" + Ku.datasetColor(o) }),
        self ? el("b", { text: "itself (self-join or CTE)" }) : el("button", { type: "button", onclick: () => select(o), text: Ku.short(o) }),
        el("span", { class: "keys" }, [...new Set(js.map((j) => j.label))].map((k) => el("code", { text: k })))));
      for (const j of js) {
        const fx = TK.effect(j.effect);
        box.append(el("div", { class: "inst", style: "border-left-color:" + fx.color },
          el("div", { class: "m" }, "in ", P.models[j.model] ? el("b", { text: Ku.short(j.model) }) : Ku.short(j.model), j.row.scope !== "main" ? el("span", { class: "faint", text: " · " + j.row.scope }) : null),
          el("code", { class: "sql", text: j.cond }),
          el("div", { class: "meta", text: fx.label + (j.tables.length > 2 ? " · one join among " + j.tables.length + " tables" : "") + (j.extra.length ? " · also requires " + j.extra.join(" AND ") : "") + (j.inferred ? " · pairing inferred" : "") + " · seen in " + j.traced + " traced columns" })));
      }
      side.append(box);
    }
    side.append(el("button", { class: "btn", type: "button", style: "margin-top:10px", onclick: () => select(t), text: "Clear selection" }));
  }

  /* ---- table of every join ---- */
  const tbl = document.getElementById("joins");
  document.getElementById("tsub").textContent = joins.length + " join conditions; click a row to focus its first table";
  tbl.append(el("thead", {}, el("tr", {}, ["Model", "Condition", "Effect", "Tables paired", "Traced cols"].map((h, i) => el("th", { class: i === 4 ? "num" : "", text: h })))));
  const tb = el("tbody");
  joins.slice().sort((a, b) => Ku.short(a.model).localeCompare(Ku.short(b.model))).forEach((j) => {
    const fx = TK.effect(j.effect);
    tb.append(el("tr", { "data-j": j.id, tabindex: 0, style: "cursor:pointer", onclick: () => { selected = null; select(j.tables[0]); document.getElementById("graph").scrollIntoView({ behavior: "smooth", block: "center" }); }, onkeydown: (e) => { if (e.key === "Enter") { selected = null; select(j.tables[0]); } } },
      el("td", {}, el("span", { class: "dot", style: "margin-right:6px;background:" + Ku.datasetColor(j.model) }), Ku.short(j.model), j.row.scope !== "main" ? el("div", { class: "small faint", text: j.row.scope }) : null),
      el("td", { class: "cond" }, el("code", { class: "sql", text: j.cond })),
      el("td", {}, el("span", { class: "fxs" }, el("i", { style: "border-color:" + fx.color + (j.effect === "matches_only" ? ";border-top-style:dashed" : "") }), fx.label)),
      el("td", { class: "small" }, j.self ? el("span", { class: "faint", text: Ku.short(j.tables[0] || "") + " with itself" }) : j.tables.map(Ku.short).join(" ⟷ "), j.inferred ? el("div", { class: "faint", text: "pairing inferred" }) : null),
      el("td", { class: "num", text: j.traced })));
  });
  tbl.append(tb);

  // default: the most connected table
  const best = tables.map((t) => [t, partnersOf(t).size]).sort((a, b) => b[1] - a[1])[0];
  select(best ? best[0] : null);
})();
