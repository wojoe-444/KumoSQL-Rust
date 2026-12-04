/* Example 18: Grain map. */
(function () {
  "use strict";
  const Ku = window.Kumo, K = window.KUMO, P = K.project, T = K.tables, TK = window.TK;
  const el = Ku.el, S = Ku.svg, esc = Ku.esc;
  const COLOR = { derived: "var(--g-derived)", declared: "var(--g-declared)", unknown: "var(--g-unknown)" };

  /* ---- grain per table ---- */
  const G = {};
  for (const k of TK.allTables()) {
    const prof = T.profiles[k], d = T.describe[k] || {};
    if (prof) G[k] = { status: prof.grain.status, keys: prof.grain.keys || [], reason: prof.grain.reason, code: TK.reasonCode(prof.grain.reason), origin: d.grain_origin || null, source: false };
    else if (d.grain_status === "declared") G[k] = { status: "declared", keys: d.grain || [], reason: null, code: null, origin: d.grain_origin, source: true };
    else G[k] = { status: "unknown", keys: [], reason: "not defined in the project", code: "undefined_source", origin: null, source: true };
  }
  const isUnknownModel = (k) => P.models[k] && G[k].status === "unknown";
  const keylessSource = (k) => Ku.isSource(k) && G[k].status === "unknown";

  // where is grain lost? (derived on this page from reasons + graph)
  const LOSS = {};
  for (const k of Object.keys(P.models)) {
    if (!isUnknownModel(k)) continue;
    const ups = P.upstream[k] || [];
    if (G[k].code === "union_mixed_grain" || G[k].code === "fan_out_join") LOSS[k] = "own_sql";
    else if (ups.some(keylessSource)) LOSS[k] = "at_source";
    else if (ups.some(isUnknownModel)) LOSS[k] = "inherited";
    else LOSS[k] = "other";
  }
  const LOSS_TEXT = {
    own_sql: "lost in its own SQL",
    at_source: "lost where it reads a keyless source",
    inherited: "inherited from an unknown-grain input",
    other: "unknown",
  };

  /* ---- stats ---- */
  const models = Object.keys(P.models);
  const cnt = (f) => models.filter(f).length;
  const statsEl = document.getElementById("stats");
  const stat = (v, k, small, color) => el("div", { class: "stat", style: color ? "border-top:3px solid " + color : "" }, el("div", { class: "v", html: esc(v) + (small ? "<small>" + esc(small) + "</small>" : "") }), el("div", { class: "k", text: k }));
  statsEl.append(
    stat(cnt((k) => G[k].status === "derived"), "models with a derived grain", "of " + models.length, COLOR.derived),
    stat(cnt((k) => G[k].status === "declared"), "models with a declared grain", "", COLOR.declared),
    stat(cnt((k) => G[k].status === "unknown"), "models with an unknown grain", "", COLOR.unknown),
    stat(Object.keys(P.sources).filter((k) => G[k].status === "declared").length, "sources with a Malloy key", "of " + Object.keys(P.sources).length),
    stat(cnt((k) => LOSS[k] === "own_sql" || LOSS[k] === "at_source"), "models where grain is lost", cnt((k) => LOSS[k] === "inherited") + " more inherit it"),
  );

  /* ---- legend ---- */
  const legend = document.getElementById("legend");
  const sq = (c, dashed) => el("span", { style: "display:inline-block;width:14px;height:12px;border-radius:3px;background:color-mix(in srgb," + c + " 18%, var(--panel));border:1.5px " + (dashed ? "dashed" : "solid") + " " + c });
  legend.append(
    el("span", { class: "sw" }, sq(COLOR.derived), "derived"),
    el("span", { class: "sw" }, sq(COLOR.declared), "declared (Malloy)"),
    el("span", { class: "sw" }, sq(COLOR.unknown), "unknown"),
    el("span", { class: "sw" }, sq("var(--ink-3)", true), "source, no key known"),
    el("span", { class: "sw" }, el("span", { class: "line dash", style: "border-color:var(--g-unknown)" }), "grain lost here"),
    el("span", { class: "sw" }, el("span", { class: "line", style: "border-color:var(--g-unknown);opacity:.5" }), "unknown grain passed on"),
  );

  /* ---- DAG ---- */
  const dagEl = document.getElementById("dag");
  const unreadBox = document.getElementById("unread");
  let graph = null, selected = null, reasonSel = null;
  const W = 186, H = 36;

  function sub(k) {
    const g = G[k];
    if (g.keys.length) return { text: (g.status === "declared" ? "key: " : "") + g.keys.join(" · "), cls: "keys" };
    if (g.source) return { text: "not defined here: no key known", cls: "why" };
    const R = TK.REASON[g.code];
    return { text: R ? R.title : g.reason || "unknown", cls: "why" };
  }

  function draw() {
    const keys = TK.allTables().filter((k) => unreadBox.checked || !Ku.isSource(k) || (P.downstream[k] || []).length);
    graph = TK.dag({
      keys, nodeW: W, nodeH: H, colGap: 36, rowGap: 7, pad: 14, groupGap: 6,
      ariaLabel: "Pipeline colored by grain status",
      label: (k) => Ku.short(k) + ": grain " + G[k].status + (G[k].keys.length ? " (" + G[k].keys.join(", ") + ")" : ""),
      edgeAttrs: (u, v) => {
        if (!isUnknownModel(v)) return null;
        if (LOSS[v] === "at_source" && keylessSource(u)) return { class: "edge loss" };
        if (isUnknownModel(u) || keylessSource(u)) return { class: "edge inherit" };
        return null;
      },
      onSelect: (k) => select(selected === k ? null : k),
      onHover: (k, e) => {
        if (!k) return TK.tip.hide();
        const g = G[k];
        let h = "<b>" + esc(Ku.short(k)) + "</b> <span class='faint'>" + esc(TK.kindOf(k)) + "</span><br>Grain <b style='color:" + COLOR[g.status] + "'>" + esc(g.status) + "</b>";
        if (g.keys.length) h += ": <code>" + g.keys.map(esc).join(", ") + "</code>";
        if (g.origin) h += "<br><span class='faint'>" + esc(g.origin) + "</span>";
        if (g.status === "unknown" && !g.source) h += "<br>" + esc((TK.REASON[g.code] || {}).title || g.reason) + "<br><span class='faint'>" + esc(LOSS_TEXT[LOSS[k]]) + "</span>";
        if (g.source && g.status === "unknown") h += "<br><span class='faint'>The project does not define this table, so its key is unknown.</span>";
        TK.tip.show(h, e);
      },
      drawNode: (g, k) => {
        const st = G[k].status;
        const src = G[k].source && st === "unknown";
        const c = src ? "var(--ink-3)" : COLOR[st];
        g.append(S("rect", { class: "box", width: W, height: H, rx: 6, style: "fill:color-mix(in srgb," + c + " " + (src ? 4 : 14) + "%, var(--panel));stroke:" + c + ";stroke-width:" + (src ? 1 : 1.4) + (src ? ";stroke-dasharray:4 3" : "") }));
        g.append(S("circle", { cx: 11, cy: 12, r: 3.5, style: "fill:" + Ku.datasetColor(k) }));
        g.append(S("text", { x: 19, y: 15.5, text: TK.fit(Ku.table(k), W - 28 - (LOSS[k] === "own_sql" || LOSS[k] === "at_source" ? 14 : 0), 12, false, 500), style: "font-weight:500" }));
        const s = sub(k);
        g.append(S("text", { class: s.cls, x: 9, y: 29, text: TK.fit(s.text, W - 16, s.cls === "keys" ? 10 : 10.5, s.cls === "keys") }));
        if (LOSS[k] === "own_sql" || LOSS[k] === "at_source") {
          g.append(S("text", { class: "marker", x: W - 8, y: 15, "text-anchor": "end", style: "fill:var(--g-unknown)", text: "!" }), S("title", { text: "Grain is lost here" }));
        }
      },
    });
    // column headings
    const heads = ["Sources", "Layer 1", "Layer 2", "Layer 3", "Layer 4", "Layer 5", "Layer 6"];
    graph.cols.forEach((c, i) => {
      if (!c.length) return;
      graph.svg.append(S("text", { class: "colhead", x: 14 + i * (W + 36), y: 10, text: heads[i] || "Layer " + i }));
    });
    // make room for the headings
    const vb = graph.svg.getAttribute("viewBox").split(" ").map(Number);
    graph.svg.setAttribute("viewBox", vb[0] + " " + (vb[1] - 10) + " " + vb[2] + " " + (vb[3] + 10));
    graph.svg.setAttribute("height", vb[3] + 10);
    dagEl.replaceChildren(graph.svg);
    applyHighlight();
  }

  function applyHighlight() {
    if (!graph) return;
    const svg = graph.svg;
    let hl = null;
    if (selected && graph.nodes[selected]) {
      const set = new Set(graph.nodes ? Object.keys(graph.nodes) : []);
      hl = new Set([selected, ...TK.upstreamClosure(selected, set), ...TK.downstreamClosure(selected, set)]);
    } else if (reasonSel) {
      hl = new Set(Object.keys(graph.nodes).filter((k) => reasonMembers(reasonSel).includes(k)));
    }
    svg.classList.toggle("dimming", !!hl);
    for (const [k, n] of Object.entries(graph.nodes)) {
      n.g.classList.toggle("hl", !!hl && hl.has(k));
      n.g.classList.toggle("sel", k === selected);
    }
    for (const e of graph.edges) e.el.classList.toggle("hl", !!hl && hl.has(e.u) && hl.has(e.v) && (!!selected || false));
  }

  /* ---- reasons ---- */
  const GROUPS = [
    { id: "union_mixed_grain", match: (k) => G[k].code === "union_mixed_grain" },
    { id: "fan_out_join", match: (k) => G[k].code === "fan_out_join" },
    { id: "source_without_grain:at_source", base: "source_without_grain", match: (k) => G[k].code === "source_without_grain" && LOSS[k] === "at_source", title: "Reads a source with no known key", extra: "These models read such a source directly, so this is where the grain is lost." },
    { id: "source_without_grain:inherited", base: "source_without_grain", match: (k) => G[k].code === "source_without_grain" && LOSS[k] === "inherited", title: "Inherits an unknown grain", extra: "KumoSQL gives the same reason code, source_without_grain, but these models only reach keyless sources through other unknown-grain models. The grain was already lost upstream." },
  ];
  function reasonMembers(id) {
    const gdef = GROUPS.find((x) => x.id === id);
    return gdef ? models.filter(gdef.match) : [];
  }
  const reasonsEl = document.getElementById("reasons");
  document.getElementById("unk-sub").textContent = cnt((k) => G[k].status === "unknown") + " models, grouped by KumoSQL's reason code";
  for (const gdef of GROUPS) {
    const ms = reasonMembers(gdef.id);
    if (!ms.length) continue;
    const code = gdef.base || gdef.id;
    const R = TK.REASON[code] || { title: code, text: "" };
    const details = ms.map((k) => G[k].reason).filter((r) => r && r.includes(":")).map((r) => r.split(":").slice(1).join(":").trim());
    const btn = el("button", { class: "reason", type: "button", "aria-pressed": "false", onclick: () => { reasonSel = reasonSel === gdef.id ? null : gdef.id; selected = null; syncReasonButtons(); applyHighlight(); renderDetail(); } },
      el("h3", {}, gdef.title || R.title, el("span", { class: "n", text: ms.length + (ms.length === 1 ? " model" : " models") })),
      el("p", { text: gdef.base ? (gdef.id.endsWith("at_source") ? R.text : gdef.extra) : R.text }),
      gdef.extra && gdef.id.endsWith("at_source") ? el("p", { text: gdef.extra }) : null,
      details.length ? el("p", { text: "KumoSQL adds: " + [...new Set(details)].join("; ") + "." }) : null,
      el("div", { class: "who" }, ms.map((k) => el("span", { class: "tag" }, el("span", { class: "dot", style: "background:" + Ku.datasetColor(k) }), Ku.short(k)))),
      el("div", { class: "code", style: "margin-top:6px", text: "reason code: " + code }));
    btn.dataset.id = gdef.id;
    reasonsEl.append(btn);
  }
  function syncReasonButtons() { for (const b of reasonsEl.querySelectorAll(".reason")) b.setAttribute("aria-pressed", String(b.dataset.id === reasonSel)); }

  /* ---- detail ---- */
  const detailEl = document.getElementById("detail");
  function select(k) { selected = k; reasonSel = null; syncReasonButtons(); applyHighlight(); renderDetail(); }
  function renderDetail() {
    detailEl.replaceChildren();
    const k = selected;
    if (!k) {
      detailEl.append(el("p", { class: "muted", text: "Click a table in the map to see its grain, where it came from and what it passes on." }),
        el("p", { class: "small faint", style: "margin-top:8px", text: "Tip: tables marked ! are where grain is lost; follow the red edges to see how far the gap travels." }));
      return;
    }
    const g = G[k];
    detailEl.append(el("p", { class: "eyebrow", html: '<span class="dot" style="background:' + Ku.datasetColor(k) + '"></span> ' + esc(Ku.dataset(k)) + " · " + esc(TK.kindOf(k)) }), el("h3", { text: Ku.table(k) }));
    const kv = el("dl", { class: "kv" });
    const add = (a, b) => kv.append(el("dt", { text: a }), el("dd", {}, b));
    add("Grain", el("span", {}, el("span", { class: "pill" }, el("i", { style: "background:" + COLOR[g.status] }), g.status), " ", g.keys.length ? el("span", { class: "mono small", text: g.keys.join(", ") }) : null));
    if (g.origin) add("Origin", g.origin);
    if (g.status === "unknown") {
      if (g.source) add("Why", "The project does not define this table, so KumoSQL cannot see which columns identify a row.");
      else {
        add("Why", (TK.REASON[g.code] || {}).text || g.reason);
        add("Reason", el("code", { text: g.reason }));
        add("Lost?", LOSS_TEXT[LOSS[k]]);
      }
    }
    const ups = P.upstream[k] || [];
    if (ups.length) add("Inputs", el("div", {}, ups.map((u) => el("div", { class: "small" }, el("span", { class: "pill", style: "margin-right:6px" }, el("i", { style: "background:" + (G[u].source && G[u].status === "unknown" ? "var(--ink-3)" : COLOR[G[u].status]) }), G[u].source && G[u].status === "unknown" ? "no key" : G[u].status), Ku.short(u)))));
    const downs = P.downstream[k] || [];
    if (downs.length) {
      const unk = downs.filter(isUnknownModel).length;
      add("Readers", downs.length + " (" + unk + " with an unknown grain)");
    }
    detailEl.append(kv);
    const claim = Object.values(T.grain_claims).find((c) => c.table === k || claimCounterpart(c) === k);
    if (claim) detailEl.append(el("p", { class: "path", html: "Malloy claims <code>" + esc(claim.keys.join(", ")) + "</code> for <code>" + esc(TK.colRef(claim.table + ".x").replace(/\.x$/, "")) + "</code>" + (claim.in_project ? " (applied)." : ", a dataset the project does not build, so it is not applied. See the table below.") }));
    detailEl.append(el("button", { class: "btn", type: "button", style: "margin-top:12px", onclick: () => select(null), text: "Clear selection" }));
  }

  /* ---- Malloy claims ---- */
  function claimCounterpart(c) {
    const b = c.table.split(".");
    if (b.length < 3) return null;
    const k = b[0] + "." + b[1] + "_company_dev." + b.slice(2).join(".");
    return P.models[k] ? k : null;
  }
  const claims = Object.values(T.grain_claims);
  const outside = claims.filter((c) => !c.in_project);
  document.getElementById("claims-sub").textContent = claims.length + " claims · " + (claims.length - outside.length) + " apply · " + outside.length + " name a dataset the project does not build";
  document.getElementById("claims-note").innerHTML =
    "<b>What <code>in_project: false</code> means.</b> A Malloy <code>primary_key</code> states a grain from outside the SQL. KumoSQL applies it only when the table it names is part of this project. " +
    "The claims below with <code>in_project: false</code> name datasets such as <code>cta_analytics</code> and <code>org_reporting</code>, but Dataform compiles this project with a schema suffix into <code>cta_analytics_company_dev</code> and <code>org_reporting_company_dev</code>. " +
    "To KumoSQL these are different tables, most likely the production copies of the same models, so it records the claims and does not use them. The <i>compare</i> column puts each claim next to the grain KumoSQL found for the same-named development model, for you to judge. It is not applied anywhere on this page.";
  const tbl = document.getElementById("claims");
  tbl.append(el("thead", {}, el("tr", {}, ["Claim names", "Keys", "Stated in", "In project", "What KumoSQL did", "Compare (not applied)"].map((h) => el("th", { text: h })))));
  const tb = el("tbody");
  claims.sort((a, b) => b.in_project - a.in_project || a.table.localeCompare(b.table));
  for (const c of claims) {
    const name = TK.colRef(c.table + ".x").replace(/\.x$/, "");
    const cp = claimCounterpart(c);
    let did, cmp;
    if (c.in_project) {
      const readers = (P.downstream[c.table] || []).filter((d) => (G[d].origin || "").includes(c.origin.replace(/^Malloy primary_key in /, "")));
      did = el("div", {}, el("span", { class: "pill" }, el("i", { style: "background:" + COLOR.declared }), "applied"), el("div", { class: "small muted", style: "margin-top:3px", text: "This source is declared in the project, so its grain becomes declared." + (readers.length ? " Used to derive the grain of " + readers.map(Ku.short).join(", ") + "." : "") }));
      cmp = el("span", { class: "faint small", text: "-" });
    } else {
      did = el("div", {}, el("span", { class: "pill" }, el("i", { style: "background:var(--ink-3)" }), "recorded, not applied"), el("div", { class: "small muted", style: "margin-top:3px", text: "No table " + name + " in the project." }));
      if (cp) {
        const g = G[cp];
        const same = g.keys.length && g.keys.length === c.keys.length && c.keys.every((x) => g.keys.includes(x));
        const subset = g.keys.length && c.keys.every((x) => g.keys.includes(x)) && !same;
        const verdict = g.status === "unknown" ? "KumoSQL: unknown; the claim would fill this gap"
          : same ? "same keys as derived"
          : subset ? "claim is narrower than the derived keys (" + g.keys.length + " columns); the extra derived keys would then depend on the claimed key"
          : "keys differ from derived";
        cmp = el("div", { class: "vs" }, el("div", {}, el("span", { class: "dot", style: "background:" + Ku.datasetColor(cp) + ";margin-right:6px" }), el("code", { text: Ku.short(cp) }), " in the project"),
          el("div", { style: "margin-top:3px" }, el("span", { class: "pill" }, el("i", { style: "background:" + COLOR[g.status] }), g.status), " ", g.keys.length ? el("span", { class: "mono small", text: g.keys.join(", ") }) : null),
          el("div", { class: "small muted", style: "margin-top:3px", text: verdict }));
      } else cmp = el("span", { class: "faint small", text: "no same-named model" });
    }
    tb.append(el("tr", {},
      el("td", {}, el("code", { text: name })),
      el("td", {}, el("code", { text: c.keys.join(", ") })),
      el("td", { class: "small muted", text: c.origin.replace(/^Malloy primary_key in /, "") }),
      el("td", { class: "st" }, el("code", { text: String(c.in_project) })),
      el("td", {}, did),
      el("td", {}, cmp)));
  }
  tbl.append(tb);

  unreadBox.addEventListener("change", draw);
  draw();
  select("monorail-sample.org_reporting_company_dev.staff_utilization_daily");
})();
