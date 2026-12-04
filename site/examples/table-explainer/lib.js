/* Shared by the five "Tables" examples (each folder carries its own copy).
 * TK.meaning()   rewrites KumoSQL meaning tokens (col:, agg:, expr:, const:, opaque:) as readable SQL.
 * TK.dag()       a hand-rolled layered DAG in SVG (layers from Kumo.layer, barycenter ordering).
 * TK.tip         a shared tooltip.
 * No network requests. */
(function () {
  "use strict";
  const K = window.KUMO, P = K.project, Ku = window.Kumo;
  const SUFFIX = "_company_dev";
  const own = (o, k) => o && Object.prototype.hasOwnProperty.call(o, k);

  function colRef(path) {
    const b = String(path).split(".");
    if (b.length >= 4) b.shift();
    if (b[0] && b[0].endsWith(SUFFIX)) b[0] = b[0].slice(0, -SUFFIX.length);
    return b.join(".");
  }
  function sqlText(s) {
    if (s == null) return "";
    return String(s)
      .replace(/`([^`]+)`/g, (_, t) => Ku.short(t))
      .replace(/\s+/g, " ")
      .trim();
  }
  function meaning(m) {
    if (m == null) return null;
    return sqlText(
      String(m)
        .replace(/\bcol:([A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+)+)/g, (_, p) => colRef(p))
        .replace(/\b(agg|expr|const|opaque):/g, "")
        .replace(/\bjoin:/g, "join on ")
    );
  }
  function columnsOf(t) {
    if (own(P.models, t)) return P.models[t].output_columns || [];
    if (own(P.sources, t)) return P.sources[t].columns || [];
    return [];
  }
  function hasColumn(t, c) { return columnsOf(t).includes(c); }
  function allTables() { return Object.keys(P.sources).concat(Object.keys(P.models)); }
  function kindOf(t) { return own(P.models, t) ? P.models[t].kind : own(P.sources, t) ? "source" : "unknown"; }

  const EFFECT = {
    limits_rows: { color: "var(--fx-limits)", label: "limits rows", hint: "rows without a match or failing the test are dropped" },
    matches_only: { color: "var(--fx-matches)", label: "matches only", hint: "outer join: unmatched rows stay, only the matched values change" },
    excludes_rows: { color: "var(--fx-excludes)", label: "excludes rows", hint: "rows that match are removed" },
    feeds_value: { color: "var(--fx-feeds)", label: "feeds a value", hint: "only feeds a computed value" },
  };
  const effect = (e) => EFFECT[e] || { color: "var(--ink-3)", label: String(e || "unknown").replace(/_/g, " "), hint: "" };
  const KIND = { where: "W", join: "J", having: "H", qualify: "Q", exists: "E", in_subquery: "I" };

  /* --- tooltip --- */
  let tipEl = null;
  const tip = {
    show(html, evt) {
      if (!tipEl) { tipEl = document.createElement("div"); tipEl.className = "tooltip"; tipEl.setAttribute("role", "status"); document.body.append(tipEl); }
      tipEl.innerHTML = html;
      tipEl.style.display = "block";
      tip.move(evt);
    },
    move(evt) {
      if (!tipEl || !evt) return;
      let x, y;
      if (evt.clientX != null && evt.type && evt.type.startsWith("mouse")) { x = evt.clientX + 14; y = evt.clientY + 14; }
      else { const r = (evt.currentTarget || evt.target).getBoundingClientRect(); x = r.left; y = r.bottom + 8; }
      const w = tipEl.offsetWidth, h = tipEl.offsetHeight;
      if (x + w > innerWidth - 8) x = Math.max(8, innerWidth - w - 8);
      if (y + h > innerHeight - 8) y = Math.max(8, y - h - 28);
      tipEl.style.left = x + "px"; tipEl.style.top = y + "px";
    },
    hide() { if (tipEl) tipEl.style.display = "none"; },
  };

  /* --- text fitting for SVG labels --- */
  let measureCtx = null;
  function textWidth(s, font) {
    if (!measureCtx) measureCtx = document.createElement("canvas").getContext("2d");
    measureCtx.font = font;
    return measureCtx.measureText(s).width;
  }
  const BODY_FONT = 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif';
  const MONO_FONT = 'ui-monospace, "Cascadia Mono", "SF Mono", Menlo, Consolas, monospace';
  function fit(s, px, size, mono, weight) {
    const font = (weight || 400) + " " + size + "px " + (mono ? MONO_FONT : BODY_FONT);
    if (textWidth(s, font) <= px) return s;
    let lo = 0, hi = s.length;
    while (lo < hi) { const mid = (lo + hi + 1) >> 1; if (textWidth(s.slice(0, mid) + "…", font) <= px) lo = mid; else hi = mid - 1; }
    return s.slice(0, lo) + "…";
  }

  /* --- layered DAG ---
   * opts: keys, nodeW, nodeH, colGap, rowGap, pad, drawNode(g, key, box), edgeAttrs(u, v) -> attrs | null,
   *       onSelect(key), onHover(key|null, evt), label(key) for aria. */
  function dag(opts) {
    const keys = opts.keys.slice();
    const set = new Set(keys);
    const W = opts.nodeW || 190, H = opts.nodeH || 26, CG = opts.colGap || 56, RG = opts.rowGap || 8, PAD = opts.pad || 12;
    const ok = opts.edgeOk || (() => true);
    const ups = (k) => (P.upstream[k] || []).filter((u) => set.has(u) && ok(u, k));
    const downs = (k) => (P.downstream[k] || []).filter((d) => set.has(d) && ok(k, d));
    const layerOf = {};
    const cols = [];
    for (const k of keys) { const l = opts.layer ? opts.layer(k) : Ku.layer(k); layerOf[k] = l; (cols[l] = cols[l] || []).push(k); }
    for (let i = 0; i < cols.length; i++) cols[i] = cols[i] || [];
    const dsIdx = (k) => Ku.datasets().indexOf(Ku.dataset(k));
    for (const c of cols) c.sort((a, b) => dsIdx(a) - dsIdx(b) || Ku.table(a).localeCompare(Ku.table(b)));
    const pos = {};
    const setPos = () => { for (const c of cols) c.forEach((k, i) => (pos[k] = c.length > 1 ? i / (c.length - 1) : 0.5)); };
    setPos();
    const bary = (k, nb) => { const n = nb(k); if (!n.length) return null; return n.reduce((s, x) => s + pos[x], 0) / n.length; };
    for (let it = 0; it < 10; it++) {
      const down = it % 2 === 0;
      const order = down ? cols.map((_, i) => i) : cols.map((_, i) => cols.length - 1 - i);
      for (const li of order) {
        const c = cols[li];
        const val = new Map(c.map((k) => [k, bary(k, down ? ups : downs)]));
        // nodes without neighbours in that direction keep their slot value
        c.forEach((k) => { if (val.get(k) == null) val.set(k, pos[k]); });
        c.sort((a, b) => val.get(a) - val.get(b) || dsIdx(a) - dsIdx(b));
        c.forEach((k, i) => (pos[k] = c.length > 1 ? i / (c.length - 1) : 0.5));
      }
    }
    // keep sources grouped by dataset (readability), ordered by their mean reader position
    if (cols[0] && cols[0].length) {
      const groups = {};
      for (const k of cols[0]) (groups[Ku.dataset(k)] = groups[Ku.dataset(k)] || []).push(k);
      const gl = Object.values(groups).map((g) => {
        g.sort((a, b) => (bary(a, downs) ?? 0.5) - (bary(b, downs) ?? 0.5));
        return { g, v: g.reduce((s, k) => s + (bary(k, downs) ?? 0.5), 0) / g.length };
      });
      gl.sort((a, b) => a.v - b.v);
      cols[0] = gl.flatMap((x) => x.g);
      setPos();
      for (let li = 1; li < cols.length; li++) {
        const c = cols[li];
        const val = new Map(c.map((k) => [k, bary(k, ups) ?? pos[k]]));
        c.sort((a, b) => val.get(a) - val.get(b));
        c.forEach((k, i) => (pos[k] = c.length > 1 ? i / (c.length - 1) : 0.5));
      }
    }
    const groupGap = opts.groupGap || 0;
    const colHeight = (c, li) => {
      let h = c.length * (H + RG) - RG;
      if (li === 0 && groupGap) for (let i = 1; i < c.length; i++) if (Ku.dataset(c[i]) !== Ku.dataset(c[i - 1])) h += groupGap;
      return h;
    };
    const maxH = Math.max(...cols.map(colHeight));
    const box = {};
    cols.forEach((c, li) => {
      // place each node near the mean y of its inputs, keeping order and spacing
      const x = PAD + li * (W + CG);
      if (li === 0) {
        let y = PAD + (maxH - colHeight(c, 0)) / 2;
        c.forEach((k, i) => { if (i && groupGap && Ku.dataset(k) !== Ku.dataset(c[i - 1])) y += groupGap; box[k] = { x, y, w: W, h: H, layer: li }; y += H + RG; });
        return;
      }
      const want = c.map((k) => {
        const u = ups(k);
        if (!u.length) return PAD + maxH / 2;
        return u.reduce((s, x) => s + box[x].y + H / 2, 0) / u.length - H / 2;
      });
      const ys = want.slice();
      for (let i = 1; i < ys.length; i++) ys[i] = Math.max(ys[i], ys[i - 1] + H + RG);
      const overflow = ys.length ? ys[ys.length - 1] + H - (PAD + maxH) : 0;
      if (overflow > 0) for (let i = 0; i < ys.length; i++) ys[i] -= overflow;
      for (let i = ys.length - 2; i >= 0; i--) ys[i] = Math.min(ys[i], ys[i + 1] - H - RG);
      const under = ys.length ? PAD - ys[0] : 0;
      if (under > 0) for (let i = 0; i < ys.length; i++) ys[i] += under;
      c.forEach((k, i) => (box[k] = { x, y: ys[i], w: W, h: H, layer: li }));
    });
    const width = PAD * 2 + cols.length * (W + CG) - CG;
    const height = PAD * 2 + maxH;
    const S = Ku.svg;
    const svg = S("svg", { viewBox: "0 0 " + width + " " + height, width, height, class: "dag", role: "group", "aria-label": opts.ariaLabel || "Pipeline graph" });
    const gEdges = S("g", { class: "edges" });
    const gNodes = S("g", { class: "nodes" });
    svg.append(gEdges, gNodes);
    const edges = [];
    for (const v of keys) for (const u of ups(v)) {
      const a = box[u], b = box[v];
      const x1 = a.x + a.w, y1 = a.y + a.h / 2, x2 = b.x, y2 = b.y + b.h / 2;
      const c = Math.max(30, (x2 - x1) * 0.5);
      const d = "M" + x1 + "," + y1 + " C" + (x1 + c) + "," + y1 + " " + (x2 - c) + "," + y2 + " " + x2 + "," + y2;
      const extra = (opts.edgeAttrs && opts.edgeAttrs(u, v)) || {};
      const p = S("path", Object.assign({ d, class: "edge" }, extra));
      gEdges.append(p);
      edges.push({ u, v, el: p });
    }
    const nodes = {};
    for (const k of keys) {
      const bx = box[k];
      const g = S("g", { class: "node", transform: "translate(" + bx.x + "," + bx.y + ")", tabindex: opts.onSelect ? 0 : null, role: opts.onSelect ? "button" : null, "aria-label": opts.label ? opts.label(k) : Ku.short(k), "data-key": k });
      opts.drawNode(g, k, bx);
      if (opts.onSelect) {
        g.addEventListener("click", () => opts.onSelect(k));
        g.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); opts.onSelect(k); } });
      }
      if (opts.onHover) {
        g.addEventListener("mouseenter", (e) => opts.onHover(k, e));
        g.addEventListener("mousemove", (e) => tip.move(e));
        g.addEventListener("mouseleave", () => opts.onHover(null));
        g.addEventListener("focus", (e) => opts.onHover(k, e));
        g.addEventListener("blur", () => opts.onHover(null));
      }
      gNodes.append(g);
      nodes[k] = { g, box: bx };
    }
    return { svg, nodes, edges, box, width, height, cols, ups, downs };
  }

  function upstreamClosure(k, set) {
    const out = new Set();
    const st = [k];
    while (st.length) { const x = st.pop(); for (const u of P.upstream[x] || []) if (!out.has(u) && (!set || set.has(u))) { out.add(u); st.push(u); } }
    return out;
  }
  function downstreamClosure(k, set) {
    const out = new Set();
    const st = [k];
    while (st.length) { const x = st.pop(); for (const d of P.downstream[x] || []) if (!out.has(d) && (!set || set.has(d))) { out.add(d); st.push(d); } }
    return out;
  }

  function onThemeChange(fn) {
    window.addEventListener("kumo-theme", fn);
    if (window.matchMedia) {
      const mq = matchMedia("(prefers-color-scheme: dark)");
      if (mq.addEventListener) mq.addEventListener("change", fn);
    }
  }

  /* Plain-words explanations of KumoSQL reason codes. */
  const REASON = {
    source_without_grain: {
      title: "Reads a source with no known key",
      text: "Somewhere upstream it reads a table the project does not define. Without a key for that source, KumoSQL cannot say which columns identify one row here, and later models inherit the gap.",
    },
    union_mixed_grain: {
      title: "UNION of differently keyed branches",
      text: "It stacks UNION ALL branches whose rows are identified by different columns, so no single set of columns identifies a row of the result.",
    },
    fan_out_join: {
      title: "A join can multiply rows",
      text: "A join can match several rows on the other side for one input row, so the input's key no longer identifies a row after the join.",
    },
    opaque_filter: {
      title: "A filter could not be compared",
      text: "One of the conditions could not be put in a comparable form, so KumoSQL cannot say exactly which rows are kept.",
    },
    unresolved_column: { title: "Column not resolved", text: "The column could not be traced to an input column." },
    ambiguous_column: { title: "Ambiguous column", text: "The column name matches more than one input, so KumoSQL does not pick one." },
  };
  const reasonCode = (r) => String(r || "").split(":")[0].trim();

  window.TK = {
    REASON, reasonCode, colRef, sqlText, meaning, columnsOf, hasColumn, allTables, kindOf, effect, EFFECT, KIND, tip, fit, textWidth,
    dag, upstreamClosure, downstreamClosure, onThemeChange, own,
  };
})();
