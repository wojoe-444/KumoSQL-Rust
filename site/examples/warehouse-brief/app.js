/* Example 25: Warehouse brief. Every sentence is composed from window.KUMO. */
(function () {
  "use strict";
  const K = Kumo.data, P = Kumo.project, L = K.lineage, T = K.tables, C = K.checks, I = K.impact;
  const el = Kumo.el;
  const models = Object.keys(P.models), sources = Object.keys(P.sources);
  const count = (arr) => arr.reduce((m, x) => ((m[x] = (m[x] || 0) + 1), m), {});
  const pct = (a, b) => Math.round((100 * a) / b);
  const plural = (n, w, ws) => n + " " + (n === 1 ? w : ws || w + "s");
  const list = (xs) => (xs.length <= 1 ? xs.join("") : xs.slice(0, -1).join(", ") + " and " + xs[xs.length - 1]);
  const nm = (k) => el("span", { class: "nm" }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(k) }), Kumo.short(k));

  /* ---------- numbers ---------- */
  const kinds = count(models.map((k) => P.models[k].kind));
  const status = count(L.explain.map((e) => e.lineage.status));
  const transforms = count(L.explain.map((e) => e.lineage.transform));
  const unreadSources = sources.filter((k) => !(P.downstream[k] || []).length);
  const deadCount = Object.values(L.dead_columns).reduce((n, a) => n + a.length, 0);
  const deadModels = Object.keys(L.dead_columns).filter((k) => L.dead_columns[k].length);
  const unknownGrain = models.filter((k) => T.profiles[k] && T.profiles[k].grain.status === "unknown");
  const unknownRole = models.filter((k) => !T.roles[k] || T.roles[k].role === "unknown");
  const unresolved = L.explain.filter((e) => e.lineage.status === "unknown");
  const conflicts = C.project_checks.counts.findings;
  const modelDatasets = [];
  for (const k of P.topological_order) if (P.models[k] && !modelDatasets.includes(Kumo.dataset(k))) modelDatasets.push(Kumo.dataset(k));
  const sourceDatasets = [...new Set(sources.map(Kumo.dataset))].sort();
  const traced = status.traced || 0;
  const reach = sources.filter((k) => I.tables[k]).map((k) => {
    const aff = I.tables[k].affected;
    return { k, n: aff.length, breaks: aff.filter((a) => a.severity === "breaks").length, ds: [...new Set(aff.map((a) => Kumo.dataset(a.model)))] };
  }).filter((r) => r.n).sort((a, b) => b.n - a.n || b.breaks - a.breaks);

  const brief = document.getElementById("brief");
  const add = (...n) => brief.append(...n.flat().filter(Boolean));
  const h2 = (n, title, aside) => el("h2", null, el("span", { class: "n" }, n), title, aside ? el("span", { class: "aside" }, aside) : null);

  /* ---------- masthead ---------- */
  const name = (P.name || "MonoRail").replace(/\s*\(.*\)\s*$/, "");
  add(
    el("div", { class: "kicker" }, el("span", null, "WAREHOUSE BRIEF · " + name.toUpperCase()), el("span", null, "KumoSQL " + (P.kumosql_version || "") + " · commit " + String(P.source_commit || "").slice(0, 7))),
    el("h1", null, "The " + name.replace(/ Transit$/, "") + " warehouse on two pages"),
    el("p", { class: "dek" },
      "The Dataform project builds " + plural(models.length, "model") + " in " + modelDatasets.length + " datasets from " + plural(sources.length, "declared source") +
      " in " + sourceDatasets.length + " source datasets. KumoSQL traces " + pct(traced, L.explain.length) + "% of its " + L.explain.length + " model columns to their inputs and finds no analysis gaps. " +
      "The main risks are shared column names with different meanings (" + conflicts + "), " + unknownGrain.length + " models with no derivable grain, and a handful of sources that most reporting depends on, led by " +
      (reach[0] ? Kumo.short(reach[0].k) + " (" + reach[0].n + " models)" : "none") + "."));
  const figs = [
    [models.length, (kinds.view || 0) + " views, " + (kinds.table || 0) + " tables, " + (kinds.assertion || 0) + " assertions"],
    [sources.length, "declared sources; " + unreadSources.length + " unread"],
    [L.explain.length, "model columns"],
    [pct(traced, L.explain.length) + "%", "of columns traced; " + (status.constant || 0) + " constants, " + unresolved.length + " unresolved"],
    [conflicts, "definition conflicts"],
    [unknownGrain.length + "/" + models.length, "models with unknown grain"],
  ];
  add(el("div", { class: "figs" }, figs.map(([v, l]) => el("div", null, el("b", null, String(v)), el("span", null, l)))));
  const TORDER = ["passthrough", "rename", "computed", "aggregated", "windowed", "union", "literal", "unknown"];
  const tr = TORDER.filter((t) => transforms[t]);
  add(el("div", { class: "small", style: "font-size:11.5px;color:var(--ink-3)" }, "How the " + L.explain.length + " model columns are produced"),
    el("div", { class: "mix", role: "img", "aria-label": tr.map((t) => t + " " + transforms[t]).join(", ") }, tr.map((t) => el("span", { style: "flex:" + transforms[t] + ";background:" + Kumo.transformColor(t), title: t + ": " + transforms[t] }))),
    el("div", { class: "keyline" }, tr.map((t) => el("span", null, el("i", { style: "background:" + Kumo.transformColor(t) }), t + " " + transforms[t]))));

  /* ---------- 1 domains | 2 riskiest sources ---------- */
  const KORDER = ["table", "incremental", "view", "assertion", "operation"];
  const KOPAC = { table: 1, incremental: 0.8, view: 0.55, assertion: 0.3, operation: 0.2 };
  const maxModels = Math.max(...modelDatasets.map((d) => models.filter((k) => Kumo.dataset(k) === d).length));
  const domRows = modelDatasets.map((d) => {
    const ms = models.filter((k) => Kumo.dataset(k) === d);
    const kc = count(ms.map((k) => P.models[k].kind));
    const cols = ms.reduce((n, k) => n + P.models[k].output_columns.length, 0);
    const fed = [...new Set(ms.flatMap((k) => (P.upstream[k] || []).filter((u) => P.sources[u]).map(Kumo.dataset)))].sort();
    const color = Kumo.datasetColor(d);
    return el("tr", null,
      el("td", null, el("span", { class: "nm" }, el("span", { class: "dot", style: "background:" + color }), d)),
      el("td", { style: "width:24%" }, el("div", { class: "bar", title: KORDER.filter((x) => kc[x]).map((x) => kc[x] + " " + x).join(", ") },
        KORDER.filter((x) => kc[x]).map((x) => el("span", { style: "width:" + (100 * kc[x]) / maxModels + "%;background:" + color + ";opacity:" + KOPAC[x] })))),
      el("td", { class: "num" }, String(ms.length)),
      el("td", { class: "num" }, String(cols)),
      el("td", { class: "inputs" }, fed.length ? fed.join(", ") : "models only"));
  });
  const kindKey = el("div", { class: "keyline", style: "margin-top:6px" }, KORDER.filter((x) => kinds[x]).map((x) => el("span", null, el("i", { style: "background:var(--ink-2);opacity:" + KOPAC[x] }), x)), el("span", { class: "faint" }, "bar color = dataset"));
  const domains = el("section", { class: "blk" }, h2("01", "Domains", modelDatasets.length + " model datasets"),
    el("div", { class: "wrap-x" }, el("table", { class: "mini" },
      el("thead", null, el("tr", null, el("th", null, "Dataset"), el("th", null, "Models by kind"), el("th", { class: "num" }, "Models"), el("th", { class: "num" }, "Cols"), el("th", null, "Fed by sources"))),
      el("tbody", null, domRows))), kindKey);

  const topRisk = reach.slice(0, 9);
  const maxR = Math.max(...topRisk.map((r) => r.n));
  const risk = el("section", { class: "blk" }, h2("02", "Riskiest sources", "models affected if dropped"),
    el("div", { class: "risk" }, topRisk.flatMap((r) => [
      el("span", { class: "nm", title: Kumo.short(r.k) + ": reaches " + list(r.ds) }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(r.k) }), Kumo.short(r.k)),
      el("span", { class: "rb" }, el("span", { class: "bar" },
        el("span", { style: "width:" + (100 * r.breaks) / maxR + "%;background:var(--s-breaks)" }),
        el("span", { style: "width:" + (100 * (r.n - r.breaks)) / maxR + "%;background:var(--s-indirect);opacity:0.55" })), el("b", null, String(r.n)))])),
    el("div", { class: "keyline", style: "margin-top:8px" }, el("span", null, el("i", { style: "background:var(--s-breaks)" }), "breaks directly"), el("span", null, el("i", { style: "background:var(--s-indirect);opacity:0.55" }), "affected downstream")),
    el("p", { style: "margin-top:8px;font-size:12px;color:var(--ink-2)" },
      Kumo.short(topRisk[0].k) + " alone reaches " + topRisk[0].n + " of " + models.length + " models across " + list(topRisk[0].ds) + ". " +
      plural(reach.filter((r) => r.n >= 10).length, "source") + " each reach 10 or more models; changes to them deserve a review gate."));
  add(el("div", { class: "cols2" }, domains, risk));

  /* ---------- 4 key reporting tables ---------- */
  const key = models.filter((k) => /_reporting$/.test(Kumo.dataset(k)) || Kumo.dataset(k) === "cta_analytics")
    .sort((a, b) => modelDatasets.indexOf(Kumo.dataset(a)) - modelDatasets.indexOf(Kumo.dataset(b)) || (P.downstream[b] || []).length - (P.downstream[a] || []).length || a.localeCompare(b));
  const grainCell = (k) => {
    const g = T.profiles[k] && T.profiles[k].grain;
    if (!g) return el("td", { class: "grain unk" }, "no profile");
    if (g.keys && g.keys.length) return el("td", { class: "grain", title: g.keys.join(", ") }, g.keys.slice(0, 4).join(", ") + (g.keys.length > 4 ? " +" + (g.keys.length - 4) : ""));
    return el("td", { class: "grain unk" }, "unknown: " + String(g.reason || "unstated").split(":")[0].replace(/_/g, " "));
  };
  const role = (k) => (T.roles[k] && T.roles[k].role !== "unknown" ? T.roles[k].role : null);
  const builtFrom = (k) => {
    const ups = P.upstream[k] || [];
    const allMs = ups.filter((u) => P.models[u]).map(Kumo.table);
    const ms = allMs.length > 2 ? allMs.slice(0, 2).concat(["+" + (allMs.length - 2) + " models"]) : allMs;
    const ss = ups.filter((u) => P.sources[u]);
    const sds = [...new Set(ss.map(Kumo.dataset))];
    return [ms.length ? el("span", { class: "mono", style: "font-size:11px" }, ms.join(", ")) : null,
      ms.length && ss.length ? " + " : null,
      ss.length ? plural(ss.length, "source") + " (" + sds.join(", ") + ")" : null];
  };
  let lastDs = null;
  const keyBlk = [el("section", { class: "blk full p2 longtable" }, h2("04", "Key reporting tables", key.length + " models in the reporting datasets and cta_analytics"),
    el("div", { class: "wrap-x" }, el("table", { class: "mini" },
      el("thead", null, el("tr", null, el("th", null, "Table"), el("th", null, "Kind · role"), el("th", null, "Grain: one row per"), el("th", null, "Built from"), el("th", { class: "num" }, "Cols"), el("th", { class: "num" }, "Read by"))),
      el("tbody", null, key.flatMap((k) => {
        const ds = Kumo.dataset(k);
        const head = ds !== lastDs ? el("tr", { class: "dsrow" }, el("td", { colspan: 6 }, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(ds) }), ds)) : null;
        lastDs = ds;
        return [head, el("tr", null,
          el("td", { class: "nm" }, Kumo.table(k)),
          el("td", { style: "white-space:nowrap" }, P.models[k].kind + (role(k) ? " · " + role(k) : "")),
          grainCell(k),
          el("td", { class: "inputs" }, builtFrom(k)),
          el("td", { class: "num" }, String(P.models[k].output_columns.length)),
          el("td", { class: "num" }, String((P.downstream[k] || []).length)))];
      }).filter(Boolean))))),
    el("p", { style: "font-size:11px;color:var(--ink-3);margin-top:5px" }, "Monospace inputs are models in the project; the rest are declared sources, by dataset. Read by 0 marks an end of the pipeline: what dashboards and people consume.")];

  /* ---------- 3 gaps · 5 quality checks ---------- */
  const assertions = models.filter((k) => P.models[k].kind === "assertion");
  const qTables = models.filter((k) => P.models[k].kind !== "assertion" && T.profiles[k] && T.profiles[k].attributes.some((a) => a.column === "check_name"));
  const checkNames = (k) => {
    const a = T.profiles[k].attributes.find((x) => x.column === "check_name");
    return [...new Set((String(a && a.meaning || "").match(/const:'([^']+)'/g) || []).map((s) => s.slice(7, -1)))];
  };
  const quality = el("section", { class: "blk full" }, h2("05", "Data-quality checks", assertions.length + " assertions · " + qTables.length + " check tables"),
    el("div", { class: "cols2 tight" }, el("ul", { class: "assert" },
      assertions.map((k) => {
        const conds = ((L.model_filters[k] || {}).rows || []).filter((r) => r.kind === "where");
        return el("li", null, el("div", { class: "t" }, Kumo.table(k)),
          el("p", null, P.models[k].description || ""),
          el("p", null, "Reads " + (P.upstream[k] || []).map(Kumo.short).join(", ") + (conds.length ? "; fails on rows where " : ""),
            conds.flatMap((c, i) => [i ? " and " : "", el("code", null, c.condition)])));
      })), el("ul", { class: "assert" },
      qTables.map((k) => {
        const names = checkNames(k);
        return el("li", null, el("div", { class: "t" }, Kumo.short(k), el("span", { class: "faint", style: "font-weight:400;font-family:var(--font-body)" }, " · " + plural(names.length, "check"))),
          el("p", null, P.models[k].description ? P.models[k].description.split(". ")[0] + "." : ""),
          el("div", { class: "checks", "aria-label": "Check names" }, names.map((n) => el("span", null, n))));
      }))));

  const grainReasons = count(unknownGrain.map((k) => String(T.profiles[k].grain.reason || "unstated").split(":")[0].replace(/_/g, " ")));
  const ex = (C.project_checks.groups[0] || {}).examples || [];
  const projUnknown = (C.project_checks.unknown || []).find((u) => /deployed/.test(u.what));
  const gaps = [
    [el("b", null, unknownGrain.length + " of " + models.length + " grains unknown"), ": " + Object.entries(grainReasons).map(([r, n]) => n + " " + r).join(", ") + ". Joins on these tables can multiply rows unnoticed."],
    [el("b", null, conflicts + " column names defined differently"), " across models, e.g. " + ex.slice(0, 2).map((e) => e.split(":")[0]).join(" and ") + ". Rename or share one definition.",
      ex[0] ? el("div", { class: "ex" }, ex[0].slice(0, 110) + "…") : null],
    [el("b", null, plural(unresolved.length, "column") + " unresolved"), ": " + unresolved.map((e) => Kumo.table(e.column.table) + "." + e.column.column).join(", ") + "."],
    [el("b", null, deadCount + " unused columns"), " in " + deadModels.length + " models: nothing in the project reads them. Some may feed dashboards outside it."],
    [el("b", null, unreadSources.length + " declared sources unread"), ": " + unreadSources.map(Kumo.short).slice(0, 5).join(", ") + (unreadSources.length > 5 ? " and " + (unreadSources.length - 5) + " more" : "") + "."],
    [el("b", null, unknownRole.length + " models with no clear role"), " (fact or dimension); none declares one."],
    [el("b", null, "No column types"), " for any of the " + sources.length + " sources" + (projUnknown ? ", and the deployed state of the tables is unknown without a warehouse or a schema snapshot." : ".")],
  ];
  const gapBlk = el("section", { class: "blk full" }, h2("03", "Known gaps", "what KumoSQL could not establish"), el("ol", { class: "gaps two" }, gaps.map((g) => el("li", null, ...g.filter(Boolean)))));
  add(gapBlk, keyBlk, quality);

  add(el("div", { class: "colophon" },
    el("span", null, "Composed from KumoSQL " + (P.kumosql_version || "") + " output for " + String(P.source_repo || "").replace(/^https?:\/\//, "") + " @ " + String(P.source_commit || "").slice(0, 7) + "."),
    el("span", null, "Static analysis of the SQL only; no warehouse was queried.")));

  document.getElementById("print").addEventListener("click", () => window.print());
})();
