/* Example 17: Table explainer. */
(function () {
  "use strict";
  const Ku = window.Kumo, K = window.KUMO, P = K.project, L = K.lineage, T = K.tables, TK = window.TK;
  const el = Ku.el, S = Ku.svg;

  const DEFAULT = "monorail-sample.executive_reporting_company_dev.department_scorecard";
  const QUICK = [
    DEFAULT,
    "monorail-sample.finance_reporting_company_dev.budget_variance",
    "monorail-sample.executive_reporting_company_dev.route_cost_efficiency",
    "monorail-sample.ops_reporting_company_dev.maintenance_backlog",
    "monorail-sample.cta_analytics_company_dev.ridership_monthly_by_mode",
  ].filter((k) => P.models[k]);
  const GRAIN_COLOR = { derived: "var(--g-derived)", declared: "var(--g-declared)", unknown: "var(--g-unknown)" };
  const explainBy = {};
  for (const e of L.explain) (explainBy[e.column.table] = explainBy[e.column.table] || {})[e.column.column] = e.lineage;

  /* ---- picker ---- */
  const pick = document.getElementById("pick");
  const models = Object.keys(P.models);
  for (const ds of Ku.datasets()) {
    const ks = models.filter((k) => Ku.dataset(k) === ds).sort();
    if (!ks.length) continue;
    const og = el("optgroup", { label: ds });
    for (const k of ks) og.append(el("option", { value: k, text: Ku.short(k) }));
    pick.append(og);
  }
  const quick = document.getElementById("quick");
  for (const k of QUICK) quick.append(el("button", { type: "button", "data-k": k, onclick: () => show(k) }, el("span", { class: "dot", style: "background:" + Ku.datasetColor(k) }), Ku.table(k)));
  pick.addEventListener("change", () => show(pick.value));

  const view = document.getElementById("view");
  const sectionTitle = (t, sub) => el("div", { class: "section-title" }, el("h2", { text: t }), sub ? el("span", { class: "small", text: sub }) : null);
  const tbtn = (k) => el("button", { type: "button", onclick: () => (P.models[k] ? show(k) : null), title: P.models[k] ? "Explain " + Ku.short(k) : Ku.short(k) + " (source)", disabled: !P.models[k] },
    el("span", { class: "dot", style: "background:" + Ku.datasetColor(k) }), Ku.short(k));

  function show(key, fromHash) {
    if (!P.models[key]) key = DEFAULT;
    pick.value = key;
    for (const b of quick.querySelectorAll("button")) b.setAttribute("aria-pressed", String(b.getAttribute("data-k") === key));
    if (!fromHash) { try { history.replaceState(null, "", "#t=" + encodeURIComponent(Ku.short(key))); } catch (e) { /* file: */ } }
    const m = P.models[key], d = T.describe[key] || {}, prof = T.profiles[key];
    const role = T.roles[key] || {};
    const docs = P.column_docs[key] || {};
    view.replaceChildren();

    /* ---- hero: identity + what one row is | neighbourhood ---- */
    const left = el("div", { class: "panel" });
    left.append(
      el("p", { class: "eyebrow", html: '<span class="dot" style="background:' + Ku.datasetColor(key) + '"></span> ' + Ku.esc(Ku.dataset(key)) }),
      el("h2", { text: Ku.table(key) }),
      m.description ? el("p", { class: "muted", text: m.description }) : el("p", { class: "faint", text: "No description." }),
      el("div", { class: "meta" },
        el("span", { class: "tag", text: m.kind }),
        el("span", { class: "tag", text: "role: " + (role.role || "unknown") + (role.confidence ? " (" + role.confidence + ")" : ""), title: role.reason || "" }),
        (m.tags || []).map((t) => el("span", { class: "tag", text: "#" + t })),
        el("span", { class: "tag mono", text: m.path })),
      d.answer ? el("p", { class: "answer", text: d.answer }) : "",
    );
    const g = prof ? prof.grain : { keys: [], status: "unknown", reason: null };
    const rowis = el("div", { class: "rowis" }, el("h3", { class: "label", text: "What one row is" }));
    if (g.keys && g.keys.length) {
      rowis.append(
        el("div", { class: "big" }, el("i", { style: "background:" + GRAIN_COLOR[g.status] }), "One row per ", ...g.keys.flatMap((k, i) => [i ? (i === g.keys.length - 1 ? " and " : ", ") : "", el("code", { text: k })])),
        el("p", { class: "small muted", text: "Grain " + g.status + (d.grain_origin ? ", " + d.grain_origin : "") + ". " + (g.status === "derived" ? "KumoSQL read the keys from the query's GROUP BY or DISTINCT, so each combination appears once." : "") }),
      );
    } else {
      const code = TK.reasonCode(g.reason);
      const R = TK.REASON[code];
      rowis.append(
        el("div", { class: "big" }, el("i", { style: "background:" + GRAIN_COLOR.unknown }), "Unknown: ", R ? R.title.toLowerCase() : g.reason || "no reason given"),
        el("p", { class: "small muted", text: (R ? R.text : "") + (g.reason && g.reason.includes(":") ? " KumoSQL says: " + g.reason.split(":").slice(1).join(":").trim() + "." : "") }),
        el("p", { class: "small faint", style: "margin-top:4px", text: "Reason code: " + (g.reason || "none") }),
      );
    }
    if (prof && prof.row_scope) {
      rowis.append(el("p", { class: "small faint", style: "margin-top:6px", text: prof.row_scope.comparable ? "Rows are comparable: every row condition could be put in a comparable form." : "Rows are not comparable: at least one row condition is opaque (" + (prof.row_scope.reason || "opaque_filter") + ")." }));
    }
    left.append(rowis);

    const right = el("div", { class: "panel mini" });
    const readers = P.downstream[key] || [];
    right.append(el("h3", { text: "Neighbourhood · " + (P.upstream[key] || []).length + " inputs · " + readers.length + " readers" }));
    right.append(minimap(key));
    right.append(el("p", { class: "small", style: "margin-top:8px", text: readers.length ? "Read by:" : "Nothing in the project reads it: it is an end of the pipeline, so changing it breaks no model (dashboards outside the project are not visible)." }));
    if (readers.length) right.append(el("div", { class: "readers" }, readers.map(tbtn)));
    view.append(el("div", { class: "hero" }, left, right));

    /* ---- columns grouped by upstream table ---- */
    const exp = explainBy[key] || {};
    const cols = m.output_columns || [];
    const groups = new Map();
    for (const c of cols) {
      const lin = exp[c];
      const tabs = lin ? [...new Set(lin.sources.map((s) => s.table))] : [];
      const gk = tabs.length === 1 ? tabs[0] : tabs.length === 0 ? "__none" : "__multi";
      if (!groups.has(gk)) groups.set(gk, []);
      groups.get(gk).push({ c, lin, tabs });
    }
    const order = [...groups.keys()].sort((a, b) => (a.startsWith("__") - b.startsWith("__")) || groups.get(b).length - groups.get(a).length);
    view.append(sectionTitle("Where its columns come from", cols.length + " columns from " + (P.upstream[key] || []).length + " inputs, grouped by the table each column reads"));
    const gwrap = el("div", { class: "groups" });
    for (const gk of order) {
      const items = groups.get(gk);
      const head = gk === "__none" ? [el("span", { class: "dot", style: "background:var(--t-literal)" }), el("b", { text: "No input column" }), el("span", { class: "small faint", text: "literals or unresolved" })]
        : gk === "__multi" ? [el("span", { class: "dot", style: "background:var(--ink-3)" }), el("b", { text: "Several inputs combined" })]
        : [el("span", { class: "dot", style: "background:" + Ku.datasetColor(gk) }), el("b", { html: Ku.esc(Ku.short(gk)).replace(".", ".<wbr>").replace(/_/g, "_<wbr>") })];
      const box = el("div", { class: "group" }, el("header", {}, ...head, el("span", { class: "n", text: items.length + (items.length === 1 ? " column" : " columns") })));
      for (const it of items) {
        const lin = it.lin || {};
        const tf = lin.transform || "unknown";
        const srcCols = (lin.sources || []).map((s) => (gk === "__multi" ? Ku.short(s.table) + "." : "") + s.column);
        const ex = lin.expression ? TK.sqlText(lin.expression) : "";
        const showEx = ex && !(tf === "passthrough" && srcCols.length === 1 && ex.split(".").pop() === it.c);
        const row = el("div", { class: "crow" },
          el("div", { class: "top" },
            el("span", { class: "cn", text: it.c }),
            el("span", { class: "tf" }, el("i", { style: "background:" + Ku.transformColor(tf) }), tf),
            srcCols.length && !(tf === "passthrough" && srcCols[0] === it.c) ? el("span", { class: "from", text: "← " + srcCols.join(", ") }) : null),
          showEx ? el("div", { class: "ex", text: ex }) : null,
          lin.aggregation_keys && lin.aggregation_keys.length ? el("div", { class: "gb", text: "grouped by " + lin.aggregation_keys.join(", ") }) : null,
          lin.partition_keys && lin.partition_keys.length ? el("div", { class: "gb", text: "partitioned by " + lin.partition_keys.join(", ") }) : null,
          lin.status && lin.status !== "traced" ? el("div", { class: "gb", style: "color:var(--t-unk)", text: lin.status + (lin.reason ? ": " + lin.reason : "") }) : null,
          docs[it.c] && docs[it.c].description ? el("div", { class: "doc", text: docs[it.c].description }) : null,
        );
        box.append(row);
      }
      gwrap.append(box);
    }
    view.append(gwrap);
    const tfs = [...new Set(cols.map((c) => (exp[c] || {}).transform || "unknown"))];
    view.append(el("div", { class: "legend", style: "margin-top:10px" }, el("span", { class: "label", text: "Transform" }), tfs.map((t) => el("span", { class: "sw" }, el("span", { class: "dot", style: "background:" + Ku.transformColor(t) }), t))));

    /* ---- filters ---- */
    const own = ((L.model_filters[key] || {}).rows) || [];
    const inherited = (prof && prof.row_scope && prof.row_scope.filters) || [];
    view.append(sectionTitle("The filters that limit its rows", own.length + " in its own SQL · " + inherited.length + " in the row scope"));
    const fl = el("div", { class: "filters" });
    if (!own.length) fl.append(el("p", { class: "empty", text: "Its own SQL has no WHERE, JOIN, HAVING, QUALIFY or EXISTS condition." }));
    for (const f of own) {
      const fx = TK.effect(f.effect);
      fl.append(el("div", { class: "filt", style: "border-left-color:" + fx.color },
        el("span", { class: "kbadge", style: "background:" + fx.color, title: f.kind, text: TK.KIND[f.kind] || "?" }),
        el("div", {},
          el("div", {}, el("b", { text: f.kind.toUpperCase() + " " }), el("code", { class: "sql", text: TK.sqlText(f.condition) })),
          el("div", { class: "cols", text: "columns: " + f.columns.map((c) => Ku.short(c.table) + "." + c.column).join(", ") + (f.columns_complete === false ? " (KumoSQL marks this list incomplete)" : "") }),
          el("div", { class: "scope", text: "scope: " + f.scope + (f.incremental_only ? " · incremental runs only" : "") })),
        el("span", { class: "eff", title: fx.hint, text: fx.label })));
    }
    view.append(fl);
    if (inherited.length) {
      const box = el("div", { class: "card", style: "margin-top:12px" }, el("h3", { text: "Row scope in source terms (from the profile, includes upstream conditions)" }));
      box.append(el("ul", {}, inherited.map((f) => el("li", {}, el("code", { class: "sql", text: TK.meaning(f) })))));
      view.append(box);
    }
    view.append(el("div", { class: "legend", style: "margin-top:10px" }, el("span", { class: "label", text: "Effect" }),
      ["limits_rows", "matches_only"].map((e) => el("span", { class: "sw", title: TK.effect(e).hint }, el("span", { class: "dot", style: "border-radius:2px;background:" + TK.effect(e).color }), TK.effect(e).label + ": " + TK.effect(e).hint))));

    /* ---- what it reads ---- */
    const consumed = L.consumed_columns[key] || [];
    const used = new Set(consumed.map((c) => c.table + "|" + c.column));
    const inputs = P.upstream[key] || [];
    view.append(sectionTitle("What it reads", consumed.length + " input columns used across " + inputs.length + (inputs.length === 1 ? " input" : " inputs")));
    const rw = el("div", { class: "reads" });
    for (const u of inputs) {
      const all = TK.columnsOf(u);
      const usedHere = all.filter((c) => used.has(u + "|" + c));
      const extra = consumed.filter((c) => c.table === u && !all.includes(c.column)).map((c) => c.column);
      const bar = el("span", { class: "bar", role: "img", "aria-label": usedHere.length + " of " + all.length + " columns used" }, el("span", { style: "width:" + (all.length ? (100 * usedHere.length) / all.length : 0) + "%" }));
      rw.append(el("div", { class: "input" },
        el("header", {}, el("span", { class: "dot", style: "background:" + Ku.datasetColor(u) }), P.models[u] ? el("button", { type: "button", class: "btn", style: "padding:1px 8px;font-weight:600", onclick: () => show(u), text: Ku.short(u) }) : el("b", { text: Ku.short(u) }),
          el("span", { class: "tag", text: TK.kindOf(u) }), bar, el("span", { class: "ratio", text: usedHere.length + " of " + all.length + " used" })),
        el("div", { class: "chips" }, all.map((c) => el("span", { class: "cc " + (used.has(u + "|" + c) ? "used" : "unused"), text: c, title: used.has(u + "|" + c) ? "read by " + Ku.table(key) : "not read by " + Ku.table(key) })),
          extra.map((c) => el("span", { class: "cc used", text: c, title: "consumed, but not in the input's column list" })))));
    }
    view.append(rw);
    view.append(el("div", { class: "legend", style: "margin-top:10px" },
      el("span", { class: "sw" }, el("span", { class: "cc used", text: "column" }), "read by this model"),
      el("span", { class: "sw" }, el("span", { class: "cc unused", text: "column" }), "available but not read")));

    /* ---- facts / conflicts / unknowns ---- */
    view.append(sectionTitle("Facts, definition conflicts and unknowns"));
    const facts = el("div", { class: "card" }, el("h3", { text: "Facts" }));
    const fItems = (d.facts || []).map((f) => el("li", { text: f }));
    const deadHere = (L.dead_columns[key] || []);
    const unused = d.unused_columns || [];
    if (unused.length) fItems.push(el("li", {}, el("b", { text: unused.length + " of its columns are not read " }), "by any model in the project: ", el("span", { class: "mono small", text: unused.join(", ") })));
    if (deadHere.length && deadHere.join() !== unused.join()) fItems.push(el("li", {}, el("b", { text: "Dead columns: " }), el("span", { class: "mono small", text: deadHere.join(", ") })));
    if (!readers.length) fItems.push(el("li", { text: "It is an output: no model reads it." }));
    facts.append(fItems.length ? el("ul", {}, fItems) : el("p", { class: "empty", text: "No facts were inferred." }));
    const conf = el("div", { class: "card" }, el("h3", { text: "Definition conflicts" }));
    if (d.definition_conflicts) {
      const txt = d.definition_conflicts.replace(/;\s*find_existing.*$/, "");
      const m2 = /^defined differently in other tables:\s*(.*)$/.exec(txt);
      if (m2) conf.append(el("p", { class: "small muted", text: "Column names this model shares with other models, where the other models compute them differently:" }), el("ul", {}, m2[1].split(/,\s*(?![^()]*\))/).map((x) => el("li", {}, el("span", { class: "mono", text: x })))));
      else conf.append(el("p", { class: "small", text: txt }));
    } else conf.append(el("p", { class: "empty", text: "No column here is defined differently elsewhere." }));
    const unk = el("div", { class: "card" }, el("h3", { text: "What KumoSQL could not tell" }));
    const uItems = (d.unknown || []).map((u) => {
      const code = TK.reasonCode(u.reason);
      const R = TK.REASON[code];
      return el("li", {}, el("b", { text: u.what + ": " }), R ? R.text : u.reason);
    });
    unk.append(uItems.length ? el("ul", {}, uItems) : el("p", { class: "empty", text: "Nothing listed." }));
    view.append(el("div", { class: "three" }, facts, conf, unk));
  }

  /* ---- neighbourhood minimap ---- */
  function minimap(key) {
    const ups1 = P.upstream[key] || [];
    const ups2 = ups1.flatMap((u) => P.upstream[u] || []);
    const d1 = P.downstream[key] || [];
    const d2 = d1.flatMap((u) => P.downstream[u] || []);
    const set = new Set([key, ...ups1, ...ups2, ...d1, ...d2]);
    const keys = [...set];
    // columns by distance from the table: -2, -1, 0, +1, +2 (the longer path wins)
    const col = new Map([[key, 0]]);
    ups1.forEach((k) => col.set(k, -1));
    ups2.forEach((k) => col.set(k, -2));
    d1.forEach((k) => col.set(k, 1));
    d2.forEach((k) => col.set(k, 2));
    const layers = [...new Set(col.values())].sort((a, b) => a - b);
    const many = keys.length > 14;
    const W = layers.length > 4 ? 122 : 136, H = many ? 20 : 24;
    const graph = TK.dag({
      keys, nodeW: W, nodeH: H, colGap: 26, rowGap: many ? 4 : 6, pad: 6,
      layer: (k) => layers.indexOf(col.get(k)),
      edgeOk: (u, v) => col.get(u) < col.get(v),
      ariaLabel: "Neighbourhood of " + Ku.short(key),
      label: (k) => Ku.short(k) + (P.models[k] ? "" : " (source)"),
      onSelect: (k) => { if (P.models[k] && k !== key) show(k); },
      onHover: (k, e) => { if (k) TK.tip.show("<b>" + Ku.esc(Ku.short(k)) + "</b><br><span class='faint'>" + TK.kindOf(k) + (P.models[k] && k !== key ? " · click to explain" : "") + "</span>", e); else TK.tip.hide(); },
      edgeAttrs: (u, v) => (u === key || v === key ? { class: "edge hl" } : null),
      drawNode: (g, k) => {
        const isT = k === key;
        g.append(S("rect", { class: "box", width: W, height: H, rx: 5, style: isT ? "stroke:var(--ink);stroke-width:2" : P.models[k] ? "" : "stroke-dasharray:3 2" }));
        g.append(S("rect", { x: 0, y: 0, width: 4, height: H, rx: 2, style: "fill:" + Ku.datasetColor(k) }));
        g.append(S("text", { x: 10, y: H / 2 + 4, style: isT ? "font-weight:600" : "", text: TK.fit(Ku.table(k), W - 14, 11, false, isT ? 600 : 400) }));
      },
    });
    return el("div", { class: "scroll-x" }, graph.svg);
  }

  const mh = /#t=([^&]+)/.exec(location.hash);
  const fromHash = mh ? models.find((k) => Ku.short(k) === decodeURIComponent(mh[1])) : null;
  show(fromHash || DEFAULT, true);
})();
