/* Example 14 · Most depended-on. Data: KUMO.project, KUMO.impact. No network requests. */
(function () {
  "use strict";
  const P = Kumo.project;
  const I = Kumo.data.impact;
  const el = Kumo.el, svg = Kumo.svg;
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");

  // ---- records ------------------------------------------------------------
  function stats(ci) {
    let direct = 0, indirect = 0, cols = 0, depth = 0;
    for (const a of ci.affected) {
      if (a.severity === "breaks") direct++;
      else if (a.severity === "breaks_indirectly") indirect++;
      cols += a.columns.length;
      depth = Math.max(depth, a.distance);
    }
    return { models: ci.affected.length, direct, indirect, cols, depth };
  }
  const recs = [];
  // A dropped table lists no columns per affected model, so a table's column count is derived:
  // the distinct affected-model columns across the drop_column records of its own columns.
  const tableCols = {};
  for (const [ck, rec] of Object.entries(I.columns)) {
    if (!rec.drop_column) continue;
    const tk = ck.split(".").slice(0, 3).join(".");
    const set = (tableCols[tk] = tableCols[tk] || new Set());
    for (const a of rec.drop_column.affected) for (const c of a.columns) set.add(a.model + "." + c);
  }
  for (const [k, ci] of Object.entries(I.tables)) {
    const r = Object.assign({ id: k, grain: "tables", table: k, column: null, source: Kumo.isSource(k) }, stats(ci));
    r.cols = tableCols[k] ? tableCols[k].size : 0;
    recs.push(r);
  }
  for (const [ck, rec] of Object.entries(I.columns)) {
    if (!rec.drop_column) continue;
    const tk = ck.split(".").slice(0, 3).join(".");
    recs.push(Object.assign({ id: ck, grain: "columns", table: tk, column: ck.slice(tk.length + 1), source: Kumo.isSource(tk) }, stats(rec.drop_column)));
  }
  const nameOf = (r) => Kumo.short(r.table) + (r.column ? "." + r.column : "");
  const cmp = (a, b) => b.models - a.models || b.direct - a.direct || b.cols - a.cols || b.depth - a.depth || nameOf(a).localeCompare(nameOf(b));

  // ---- state & controls ---------------------------------------------------
  const state = { grain: "columns", kind: "all", q: "", showAll: false, sel: null, hover: null };
  const segs = { fGrain: "grain", fKind: "kind" };
  for (const [id, key] of Object.entries(segs)) {
    document.querySelectorAll(`#${id} button`).forEach((b) => b.addEventListener("click", () => { state[key] = b.dataset.v; state.showAll = false; render(); }));
  }
  document.getElementById("q").addEventListener("input", (e) => { state.q = e.target.value.trim().toLowerCase(); render(); });

  function filtered() {
    return recs.filter((r) => r.grain === state.grain &&
      (state.kind === "all" || (state.kind === "source") === r.source) &&
      (!state.q || nameOf(r).toLowerCase().includes(state.q))).sort(cmp);
  }

  // ---- render -------------------------------------------------------------
  const tip = document.getElementById("tip");
  let rowEls = {}, dotEls = {};

  function render() {
    for (const [id, key] of Object.entries(segs)) document.querySelectorAll(`#${id} button`).forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.v === state[key])));
    const list = filtered();
    const reach = list.filter((r) => r.models > 0);
    if (state.sel && !list.some((r) => r.id === state.sel)) state.sel = null;
    if (!state.sel && reach.length && !state.q) state.sel = reach[0].id;
    renderTiles(list, reach);
    renderBars(reach, list.length - reach.length);
    renderSwarm(reach);
    renderDetail();
  }

  function renderTiles(list, reach) {
    const tiles = document.getElementById("tiles");
    tiles.textContent = "";
    const noun = state.grain === "columns" ? "column" : "table";
    const top = reach[0];
    const deep = reach.filter((r) => r.depth >= 3).length;
    const wide = reach.filter((r) => r.models >= 10).length;
    const t = (n, l) => tiles.append(el("div", { class: "tile" }, el("div", { class: "n", html: n }), el("div", { class: "l", text: l })));
    t(String(reach.length) + ' <small>of ' + list.length + "</small>", plural(list.length, noun).replace(/^\d+ /, "") + " with downstream reach");
    t(top ? String(top.models) : "0", top ? "most models one drop breaks (" + nameOf(top) + ")" : "no reach");
    t(String(wide), plural(wide, noun).replace(/^\d+ /, "") + " that break 10 or more models");
    t(String(deep), plural(deep, noun).replace(/^\d+ /, "") + " whose damage travels 3+ steps");
  }

  function renderBars(reach, zero) {
    const box = document.getElementById("bars");
    box.textContent = "";
    rowEls = {};
    box.append(el("div", { class: "bhead", "aria-hidden": "true" },
      el("span", { class: "num", text: "#" }), el("span", { text: state.grain === "columns" ? "Column" : "Table" }),
      el("span", { text: "Models affected" }), el("span", { class: "num c-cols", text: "Cols" }), el("span", { class: "num c-dep", text: "Depth" }),
      el("span", { class: "num", text: "Direct" })));
    const max = Math.max(1, ...reach.map((r) => r.models));
    const N = state.showAll ? reach.length : Math.min(25, reach.length);
    reach.slice(0, N).forEach((r, i) => {
      const nm = el("span", { class: "nm", title: nameOf(r) + (r.source ? " (source)" : " (model)") });
      if (r.column) nm.append(el("span", { class: "t", text: Kumo.short(r.table) + "." }), el("b", { text: r.column }));
      else nm.append(el("span", { class: "t", text: Kumo.dataset(r.table) + "." }), el("b", { text: Kumo.table(r.table) }));
      nm.append(el("span", { class: "k", text: r.source ? "source" : "model" }));
      const track = el("span", { class: "track" });
      if (r.direct) track.append(el("span", { class: "b", style: `width:${(r.direct / max) * 100}%` }));
      if (r.indirect) track.append(el("span", { class: "i", style: `width:${(r.indirect / max) * 100}%` }));
      track.append(el("span", { class: "n", text: r.models }));
      const row = el("button", {
        type: "button", class: "brow", "aria-pressed": String(r.id === state.sel),
        "aria-label": `${nameOf(r)}: ${r.models} models affected, ${r.direct} directly, ${r.indirect} indirectly, ${r.cols} columns, depth ${r.depth}`,
        onclick: () => { state.sel = r.id; syncSel(); renderDetail(); },
        onmouseenter: () => setHover(r.id), onmouseleave: () => setHover(null),
        onfocus: () => setHover(r.id), onblur: () => setHover(null),
      }, el("span", { class: "rank", text: i + 1 }), nm, track,
        el("span", { class: "num c-cols", text: r.cols }), el("span", { class: "num c-dep", text: r.depth }), el("span", { class: "num", text: r.direct }));
      rowEls[r.id] = row;
      box.append(row);
    });
    if (!reach.length) box.append(el("p", { class: "muted small", style: "padding:12px 6px", text: "Nothing matches the filters." }));
    const more = document.getElementById("more");
    more.textContent = "";
    if (reach.length > 25) {
      more.append(el("button", { type: "button", class: "btn", text: state.showAll ? "Show top 25" : "Show all " + reach.length,
        onclick: () => { state.showAll = !state.showAll; render(); } }));
    }
    if (zero) more.append(el("span", { text: plural(zero, state.grain === "columns" ? "more column" : "more table") + " reach no model at all and are left out." }));
  }

  // ---- reach vs depth -----------------------------------------------------
  let PITCH = 9, R = 3.4;
  const PER = 4;
  function renderSwarm(reach) {
    const s = document.getElementById("swarm");
    s.textContent = "";
    dotEls = {};
    const leg = document.getElementById("swLegend");
    leg.textContent = "";
    const shape = (r, x, y, rad) => {
      const fill = r.source ? "var(--ink-2)" : "var(--panel)";
      const attrs = { class: "m", fill, stroke: "var(--ink-2)", "stroke-width": r.source ? 0 : 1.5 };
      return r.grain === "tables"
        ? svg("rect", Object.assign({ x: x - rad, y: y - rad, width: rad * 2, height: rad * 2, rx: 1 }, attrs))
        : svg("circle", Object.assign({ cx: x, cy: y, r: rad }, attrs));
    };
    for (const [src, label] of [[true, "source"], [false, "model"]]) {
      leg.append(el("span", {}, svg("svg", { width: 12, height: 12, viewBox: "0 0 12 12", "aria-hidden": "true" }, shape({ source: src, grain: state.grain }, 6, 6, 4.2)), label + " " + (state.grain === "columns" ? "column" : "table")));
    }
    leg.append(el("span", { class: "faint", text: "Darker ring: selected." }));
    if (!reach.length) { s.setAttribute("viewBox", "0 0 560 60"); s.append(svg("text", { class: "axt", x: 10, y: 30, text: "Nothing to plot." })); return; }

    const maxReach = Math.max(...reach.map((r) => r.models));
    const maxDepth = Math.max(...reach.map((r) => r.depth));
    const cells = {};
    for (const r of reach) (cells[r.models + ":" + r.depth] = cells[r.models + ":" + r.depth] || []).push(r);
    Object.values(cells).forEach((c) => c.sort(cmp));
    const L = 62, RIGHT = 10, W = Math.max(300, Math.round(s.parentNode.clientWidth - 40) || 560), colW = (W - L - RIGHT) / maxReach;
    PITCH = Math.max(5, Math.min(9, (colW - 2) / 3));
    R = PITCH * 0.38;
    const per = Math.max(1, Math.min(PER, Math.floor((colW - 2) / PITCH)));
    const bandH = {};
    for (let d = 1; d <= maxDepth; d++) {
      let mx = 1;
      for (let m = 1; m <= maxReach; m++) mx = Math.max(mx, Math.ceil(((cells[m + ":" + d] || []).length) / per));
      bandH[d] = Math.max(36, mx * PITCH + 14);
    }
    let y = 8;
    const bandY = {};
    for (let d = 1; d <= maxDepth; d++) { bandY[d] = y; y += bandH[d] + 4; }
    const H = y + 34;
    s.setAttribute("viewBox", `0 0 ${W} ${H}`);
    for (let d = 1; d <= maxDepth; d++) {
      if (d % 2) s.append(svg("rect", { class: "band", x: L - 4, y: bandY[d], width: W - L - RIGHT + 8, height: bandH[d], rx: 4 }));
      s.append(svg("text", { class: "ax", x: L - 10, y: bandY[d] + bandH[d] / 2 + 4, "text-anchor": "end", text: plural(d, "step") }));
    }
    for (let m = 1; m <= maxReach; m++) {
      const cx = L + (m - 0.5) * colW;
      s.append(svg("line", { class: "grid", x1: cx, x2: cx, y1: 8, y2: y - 4 }));
      if (maxReach <= 14 || m % 2 === 0 || m === 1) s.append(svg("text", { class: "ax", x: cx, y: y + 10, "text-anchor": "middle", text: m }));
    }
    s.append(svg("text", { class: "axt", x: L + (W - L - RIGHT) / 2, y: y + 28, "text-anchor": "middle", text: "Models affected if dropped →" }));

    for (const [key, list] of Object.entries(cells)) {
      const [m, d] = key.split(":").map(Number);
      const cx = L + (m - 0.5) * colW;
      const rowsN = Math.ceil(list.length / per);
      const cy0 = bandY[d] + bandH[d] / 2 - ((rowsN - 1) * PITCH) / 2;
      list.forEach((r, i) => {
        const row = Math.floor(i / per), inRow = Math.min(per, list.length - row * per), col = i % per;
        const x = cx + (col - (inRow - 1) / 2) * PITCH, yy = cy0 + row * PITCH;
        const g = svg("g", { class: "dot", "data-id": r.id });
        g.append(svg("circle", { cx: x, cy: yy, r: PITCH / 2 + 1, fill: "transparent" }));
        g.append(shape(r, x, yy, R));
        g.addEventListener("mouseenter", (e) => { setHover(r.id); showTip(r, e); });
        g.addEventListener("mousemove", (e) => placeTip(e));
        g.addEventListener("mouseleave", () => { setHover(null); tip.hidden = true; });
        g.addEventListener("click", () => { state.sel = r.id; if (!rowEls[r.id] && !state.showAll) { state.showAll = true; render(); } else { syncSel(); renderDetail(); } scrollRow(r.id); });
        dotEls[r.id] = g;
        s.append(g);
      });
    }
    syncSel();
  }

  function showTip(r, e) {
    tip.textContent = "";
    tip.append(el("div", { style: "font-weight:600;margin-bottom:2px;overflow-wrap:anywhere", text: nameOf(r) }),
      el("div", { class: "faint small", text: (r.source ? "source " : "model ") + (r.column ? "column" : "table") }),
      el("div", { class: "small", text: `${plural(r.models, "model")} affected: ${r.direct} direct, ${r.indirect} indirect` }),
      el("div", { class: "small", text: `${plural(r.cols, "column")} read directly · depth ${r.depth}` }));
    tip.hidden = false;
    placeTip(e);
  }
  function placeTip(e) {
    const tw = tip.offsetWidth, th = tip.offsetHeight;
    let x = e.clientX + 14, y = e.clientY + 14;
    if (x + tw > window.innerWidth - 8) x = e.clientX - tw - 14;
    if (y + th > window.innerHeight - 8) y = e.clientY - th - 14;
    tip.style.left = Math.max(8, x) + "px";
    tip.style.top = Math.max(8, y) + "px";
  }

  function setHover(id) {
    state.hover = id;
    Object.entries(rowEls).forEach(([k, r]) => r.classList.toggle("hover", k === id));
    Object.entries(dotEls).forEach(([k, d]) => d.classList.toggle("dim", !!id && k !== id && k !== state.sel));
  }
  function syncSel() {
    Object.entries(rowEls).forEach(([k, r]) => r.setAttribute("aria-pressed", String(k === state.sel)));
    Object.entries(dotEls).forEach(([k, d]) => {
      d.classList.toggle("on", k === state.sel);
      if (k === state.sel) d.parentNode.append(d); // draw on top
    });
  }
  function scrollRow(id) {
    const r = rowEls[id];
    if (r) r.scrollIntoView({ block: "nearest", behavior: "smooth" });
  }
  function renderDetail() {
    const box = document.getElementById("detail");
    box.textContent = "";
    const r = recs.find((x) => x.id === state.sel);
    if (!r) { box.append(el("span", { class: "faint", text: "Select a bar or a mark to see its numbers." })); return; }
    const kind = r.column ? "drop_column" : "drop_table";
    const href = "../blast-radius/#" + new URLSearchParams({ t: r.table, c: r.column || "", k: kind }).toString();
    box.append(el("div", {}, el("b", { text: nameOf(r) }), " ", el("span", { class: "faint", text: r.source ? "(source)" : "(model)" })));
    box.append(el("div", { text: `Dropping it breaks ${plural(r.direct, "model")} directly and ${plural(r.indirect, "more model")} downstream of those, ${plural(r.depth, "step")} deep at most. ${plural(r.cols, "column")} in the directly affected models read it.` }));
    box.append(el("div", { style: "margin-top:4px" }, el("a", { href, text: "Open in Blast radius →" })));
  }

  let lastW = 0, rt = null;
  window.addEventListener("resize", () => {
    clearTimeout(rt);
    rt = setTimeout(() => {
      const w = document.getElementById("swarm").parentNode.clientWidth;
      if (Math.abs(w - lastW) > 8) { lastW = w; renderSwarm(filtered().filter((r) => r.models > 0)); }
    }, 120);
  });
  render();
  lastW = document.getElementById("swarm").parentNode.clientWidth;
})();
