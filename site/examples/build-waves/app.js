/* Example 05 · Build order: waves, critical path and a proxy-sized Gantt. */
(function () {
  "use strict";
  const P = Kumo.project;
  const el = Kumo.el, svg = Kumo.svg;

  const order = (P.topological_order || []).filter((k) => P.models[k]);
  for (const k of Object.keys(P.models)) if (!order.includes(k)) order.push(k);
  const models = order;
  const ups = (k) => (P.upstream[k] || []).filter((u) => P.models[u]);
  const allUps = (k) => P.upstream[k] || [];
  const downs = {};
  for (const m of models) for (const u of allUps(m)) (downs[u] = downs[u] || []).push(m);
  const wave = {};
  for (const m of models) wave[m] = Kumo.layer(m);
  const nW = Math.max(...models.map((m) => wave[m]));
  const size = (m) => (P.models[m].output_columns || []).length;
  const kind = (m) => P.models[m].kind;
  const waves = [];
  for (let w = 1; w <= nW; w++) waves.push(models.filter((m) => wave[m] === w));

  // critical path in hops: back from the deepest model through an input in the previous wave
  const deepest = models.filter((m) => wave[m] === nW).sort((a, b) => size(b) - size(a))[0];
  const cp = [deepest];
  while (true) {
    const cur = cp[0];
    const prev = ups(cur).filter((u) => wave[u] === wave[cur] - 1).sort((a, b) => size(b) - size(a))[0];
    if (!prev) break;
    cp.unshift(prev);
  }
  const onCp = new Set(cp);

  // schedules
  const sched = { waves: {}, asap: {} };
  let t = 0;
  const waveStart = [], waveEnd = [];
  for (let w = 1; w <= nW; w++) {
    waveStart[w] = t;
    for (const m of waves[w - 1]) sched.waves[m] = { s: t, e: t + size(m) };
    t += Math.max(...waves[w - 1].map(size));
    waveEnd[w] = t;
  }
  const spanWaves = t;
  const pred = {};
  for (const m of models) {
    let s = 0, p = null;
    for (const u of ups(m)) if (sched.asap[u].e > s || (sched.asap[u].e === s && p && size(u) > size(p))) { s = sched.asap[u].e; p = u; }
    sched.asap[m] = { s, e: s + size(m) };
    pred[m] = p;
  }
  const spanAsap = Math.max(...models.map((m) => sched.asap[m].e));
  const endW = models.filter((m) => sched.asap[m].e === spanAsap)[0];
  const cpw = [endW];
  while (pred[cpw[0]]) cpw.unshift(pred[cpw[0]]);
  const onCpw = new Set(cpw);

  const chain = (list) => list.map((m) => `<code>${Kumo.esc(Kumo.short(m))}</code>`).join(" → ");
  document.getElementById("cp-text").innerHTML = `${cp.length} models long: ${chain(cp)}`;
  document.getElementById("cpw-text").innerHTML = `${chain(cpw)} (${spanAsap} columns)`;

  // ---------- KPIs ----------
  const widest = waves.reduce((b, w, i) => (w.length > waves[b].length ? i : b), 0);
  const kpis = document.getElementById("kpis");
  const kpi = (v, l) => el("div", { class: "kpi" }, el("div", { class: "v", text: v }), el("div", { class: "l", text: l }));
  kpis.append(
    kpi(String(nW), `build waves for ${models.length} models`),
    kpi(String(waves[widest].length), `models at most in parallel (wave ${widest + 1})`),
    kpi(String(cp.length), "models on the critical path"),
    kpi(`${spanAsap} / ${spanWaves}`, "proxy span: as ready / wave by wave (output columns, illustrative)"));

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
  function tipFor(m, mode) {
    const s = mode ? sched[mode][m] : null;
    const srcs = allUps(m).filter((u) => !P.models[u]);
    return `<div class="t-h">${Kumo.esc(Kumo.short(m))}</div><div class="t-s">wave ${wave[m]} · ${kind(m)} · ${size(m)} output columns${onCp.has(m) ? " · critical path" : ""}</div>` +
      (s ? `<div class="t-s">proxy start ${s.s} → end ${s.e}</div>` : "") +
      `<div class="t-l">waits for: ${ups(m).length ? ups(m).map((u) => Kumo.esc(Kumo.short(u)) + " (w" + wave[u] + ")").join(", ") : "sources only"}</div>` +
      (srcs.length ? `<div class="t-s">plus ${srcs.length} source${srcs.length === 1 ? "" : "s"}</div>` : "") +
      `<div class="t-l">read by: ${(downs[m] || []).length ? downs[m].map((d) => Kumo.esc(Kumo.short(d))).join(", ") : "nothing (an output)"}</div>`;
  }

  // ---------- board ----------
  const board = document.getElementById("board");
  board.style.setProperty("--waves", nW);
  const sources = Object.keys(P.sources);
  const readSrc = sources.filter((s) => (downs[s] || []).length);
  const srcCol = el("div", { class: "wave src" }, el("h3", { text: "Sources" }),
    el("div", { class: "meta", text: `${sources.length} declared · ${readSrc.length} read. Ready before wave 1.` }));
  const byDs = {};
  for (const s of sources) { const d = Kumo.dataset(s); byDs[d] = byDs[d] || { n: 0, r: 0 }; byDs[d].n++; if ((downs[s] || []).length) byDs[d].r++; }
  srcCol.append(el("div", { class: "srcnote" }, el("ul", {}, Object.entries(byDs).map(([d, v]) =>
    el("li", { title: `${v.r} of ${v.n} read` }, el("span", { class: "dot", style: `background:${Kumo.datasetColor(d)}` }), d, el("span", { class: "n", text: `${v.r}/${v.n}` }))))));
  board.append(srcCol);
  const wbr = (s) => s.split("_").flatMap((p, i) => (i ? ["_", el("wbr", {}), p] : [p]));
  const cards = {};
  const maxN = Math.max(...waves.map((w) => w.length));
  waves.forEach((list, i) => {
    const w = i + 1;
    const kc = {};
    for (const m of list) kc[kind(m)] = (kc[kind(m)] || 0) + 1;
    const cols = list.reduce((a, m) => a + size(m), 0);
    const col = el("div", { class: "wave" },
      el("h3", { text: `Wave ${w} · ${list.length}` }),
      el("div", { class: "meta", text: Object.entries(kc).map(([k, n]) => `${n} ${k}${n === 1 ? "" : "s"}`).join(" · ") + ` · ${cols} columns` }),
      el("div", { class: "bar", title: `${list.length} models`, "aria-hidden": "true" }, el("i", { style: `width:${(list.length / maxN) * 100}%` })));
    const dsI = (m) => Kumo.datasets().indexOf(Kumo.dataset(m));
    const sorted = list.slice().sort((a, b) => (onCp.has(b) - onCp.has(a)) || dsI(a) - dsI(b) || order.indexOf(a) - order.indexOf(b));
    for (const m of sorted) {
      const c = el("div", { class: "card" + (onCp.has(m) ? " cp" : ""), tabindex: 0, style: `--dsc:${Kumo.datasetColor(m)}`,
        "aria-label": `${Kumo.short(m)}, wave ${w}, ${kind(m)}, ${size(m)} columns${onCp.has(m) ? ", on the critical path" : ""}` },
        onCp.has(m) ? el("span", { class: "badge", text: `Critical path ${cp.indexOf(m) + 1}/${cp.length}` }) : null,
        el("span", { class: "d", text: Kumo.dataset(m) }),
        el("span", { class: "t" }, wbr(Kumo.table(m))),
        el("span", { class: "s" }, el("span", { text: `${kind(m)} · ${size(m)} col` }), el("span", {}, el("span", { class: "rel up", text: "input" }), el("span", { class: "rel down", text: "reads it" }))));
      const on = (ev) => {
        board.classList.add("focusing");
        for (const [k, e] of Object.entries(cards)) {
          const up = ups(m).includes(k), dn = (downs[m] || []).includes(k);
          e.classList.toggle("lit", up || dn || k === m);
          e.classList.toggle("up", up); e.classList.toggle("down", dn); e.classList.toggle("self", k === m);
        }
        tip.innerHTML = tipFor(m, null); tip.hidden = false;
        if (ev) place(ev.clientX + 14, ev.clientY + 14); else { const r = c.getBoundingClientRect(); place(r.right + 8, r.top); }
      };
      const off = () => { board.classList.remove("focusing"); tip.hidden = true; };
      c.addEventListener("mouseenter", on);
      c.addEventListener("mousemove", (ev) => place(ev.clientX + 14, ev.clientY + 14));
      c.addEventListener("mouseleave", off);
      c.addEventListener("focus", () => on(null));
      c.addEventListener("blur", off);
      cards[m] = c;
      col.append(c);
    }
    board.append(col);
  });

  // ---------- gantt ----------
  const gantt = document.getElementById("gantt");
  const state = { mode: "waves" };
  const LBL = 250, ROW = 21, TOP = 40, AX = 34;
  function renderGantt() {
    gantt.textContent = "";
    const mode = state.mode, S = sched[mode];
    const rows = models.slice().sort((a, b) => mode === "waves"
      ? wave[a] - wave[b] || (onCp.has(b) - onCp.has(a)) || size(b) - size(a)
      : S[a].s - S[b].s || wave[a] - wave[b] || size(b) - size(a));
    const W = Math.max(860, gantt.clientWidth - 16);
    const span = Math.max(spanWaves, spanAsap);
    const plotW = W - LBL - 40;
    const x = (v) => LBL + (v / span) * plotW;
    const H = TOP + rows.length * ROW + AX;
    const root = svg("svg", { width: W, height: H, viewBox: `0 0 ${W} ${H}`, role: "group", "aria-label": `Proxy schedule, ${mode === "waves" ? "wave by wave" : "as soon as inputs are ready"}` });
    if (mode === "waves") {
      for (let w = 1; w <= nW; w++) {
        if (w % 2) root.append(svg("rect", { class: "wband", x: x(waveStart[w]), y: TOP - 22, width: x(waveEnd[w]) - x(waveStart[w]), height: rows.length * ROW + 22 }));
        root.append(svg("text", { class: "wlab", x: x(waveStart[w]) + 4, y: TOP - 8, text: `Wave ${w}` }));
      }
    } else root.append(svg("text", { class: "wlab", x: LBL, y: TOP - 8, text: "Each model starts when its last input finishes" }));
    // grid + axis
    const step = span > 80 ? 20 : 10;
    for (let v = 0; v <= span; v += step) {
      root.append(svg("line", { class: "ggrid", x1: x(v), y1: TOP, x2: x(v), y2: TOP + rows.length * ROW }));
      root.append(svg("text", { class: "gtick", x: x(v), y: TOP + rows.length * ROW + 14, "text-anchor": "middle", text: String(v) }));
    }
    root.append(svg("line", { class: "gaxis", x1: LBL, y1: TOP + rows.length * ROW, x2: LBL + plotW, y2: TOP + rows.length * ROW }));
    root.append(svg("text", { class: "atitle", x: LBL + plotW, y: TOP + rows.length * ROW + 29, "text-anchor": "end", text: "cumulative output columns (proxy, not time)" }));
    const hl = mode === "waves" ? onCp : onCpw;
    // critical chain connector
    const cpList = rows.filter((m) => hl.has(m)).sort((a, b) => S[a].s - S[b].s);
    for (let i = 1; i < cpList.length; i++) {
      const a = cpList[i - 1], b = cpList[i];
      const ya = TOP + rows.indexOf(a) * ROW + ROW / 2, yb = TOP + rows.indexOf(b) * ROW + ROW / 2;
      root.append(svg("path", { class: "cpline", d: `M${x(S[a].e)},${ya} L${x(S[b].s)},${ya} L${x(S[b].s)},${yb}` }));
    }
    rows.forEach((m, i) => {
      const y = TOP + i * ROW, s = S[m];
      const g = svg("g", { class: "grow", tabindex: 0, "aria-label": `${Kumo.short(m)}: start ${s.s}, end ${s.e}, wave ${wave[m]}${hl.has(m) ? ", critical" : ""}` });
      g.append(svg("rect", { x: 0, y, width: W, height: ROW, style: "fill:transparent" }));
      g.append(svg("circle", { cx: 8, cy: y + ROW / 2, r: 4, style: `fill:${Kumo.datasetColor(m)}` }));
      const lab = svg("text", { class: "glab" + (hl.has(m) ? " cp" : ""), x: 18, y: y + ROW / 2 + 4, text: Kumo.short(m) });
      g.append(lab);
      g.append(svg("rect", { class: "gbar" + (hl.has(m) ? " cp" : "") + (kind(m) === "view" ? " view" : ""), x: x(s.s), y: y + 4, width: Math.max(2, x(s.e) - x(s.s) - 1), height: ROW - 8, rx: 3 }));
      g.append(svg("text", { class: "gval", x: x(s.e) + 4, y: y + ROW / 2 + 4, text: String(size(m)) }));
      root.append(g);
      if (lab.getComputedTextLength() > LBL - 26) { let t = lab.textContent; while (t.length > 4 && lab.getComputedTextLength() > LBL - 26) { t = t.slice(0, -1); lab.textContent = t + "…"; } }
      const on = (ev) => { tip.innerHTML = tipFor(m, mode); tip.hidden = false; if (ev) place(ev.clientX + 14, ev.clientY + 14); else { const r = g.getBoundingClientRect(); place(r.left + x(s.e) + 10, r.top); } };
      g.addEventListener("mouseenter", on);
      g.addEventListener("mousemove", (ev) => place(ev.clientX + 14, ev.clientY + 14));
      g.addEventListener("mouseleave", () => { tip.hidden = true; });
      g.addEventListener("focus", () => on(null));
      g.addEventListener("blur", () => { tip.hidden = true; });
    });
    gantt.append(root);
    document.getElementById("mode-note").textContent = mode === "waves"
      ? `Proxy span ${spanWaves}: each wave waits for its largest model. Highlighted: the critical path (longest chain in hops).`
      : `Proxy span ${spanAsap}: ${spanWaves - spanAsap} shorter than wave by wave. Highlighted: the longest chain weighted by proxy size.`;
  }
  for (const b of document.querySelectorAll("[data-mode]")) {
    b.addEventListener("click", () => {
      state.mode = b.dataset.mode;
      for (const o of document.querySelectorAll("[data-mode]")) o.setAttribute("aria-checked", String(o === b));
      renderGantt();
    });
    b.addEventListener("keydown", (ev) => {
      if (ev.key !== "ArrowRight" && ev.key !== "ArrowLeft") return;
      const other = [...document.querySelectorAll("[data-mode]")].find((o) => o !== b);
      other.focus(); other.click();
    });
  }
  const gl = document.getElementById("glegend");
  const sw = (cls) => { const s = svg("svg", { width: 22, height: 10, "aria-hidden": "true" }); s.append(svg("rect", { class: "gbar " + cls, x: 0, y: 0, width: 22, height: 10, rx: 2 })); return s; };
  const ln = () => { const s = svg("svg", { width: 22, height: 10, "aria-hidden": "true" }); s.append(svg("path", { class: "cpline", d: "M0,5 L22,5" })); return s; };
  gl.append(el("span", {}, sw("cp"), "critical path"), el("span", {}, sw(""), "table or assertion"), el("span", {}, sw("view"), "view"), el("span", {}, ln(), "critical chain hand-off"), el("span", {}, "dot = dataset color; number = output columns"));

  // ---------- counts ----------
  const tbl = document.getElementById("counts");
  const kinds = [...new Set(models.map(kind))];
  tbl.append(el("thead", {}, el("tr", {}, el("th", { text: "Wave" }), el("th", { class: "num", text: "Models" }), ...kinds.map((k) => el("th", { class: "num", text: k + "s" })),
    el("th", { class: "num", text: "Output columns" }), el("th", { class: "num", text: "Largest" }), el("th", { text: "Critical path model" }))));
  const tb = el("tbody", {});
  waves.forEach((list, i) => {
    tb.append(el("tr", {}, el("td", { text: `Wave ${i + 1}` }), el("td", { class: "num", text: String(list.length) }),
      ...kinds.map((k) => el("td", { class: "num", text: String(list.filter((m) => kind(m) === k).length) })),
      el("td", { class: "num", text: String(list.reduce((a, m) => a + size(m), 0)) }),
      el("td", { class: "num", text: String(Math.max(...list.map(size))) }),
      el("td", { class: "cp", text: (list.find((m) => onCp.has(m)) && Kumo.short(list.find((m) => onCp.has(m)))) || "" })));
  });
  tbl.append(tb);

  let lastW = gantt.clientWidth;
  window.addEventListener("resize", () => { if (Math.abs(gantt.clientWidth - lastW) > 40) { lastW = gantt.clientWidth; renderGantt(); } });
  renderGantt();
})();
