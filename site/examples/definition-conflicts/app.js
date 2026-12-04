/* Example 22: Definition conflicts. */
(function () {
  "use strict";
  const K = Kumo.data, P = Kumo.project, L = K.lineage, T = K.tables, C = K.checks;
  const el = Kumo.el, esc = Kumo.esc;
  const $ = (s) => document.querySelector(s);
  const PC = C.project_checks;
  const models = Object.keys(P.models);
  const isAssertion = (k) => P.models[k] && P.models[k].kind === "assertion";

  /* ---------- names from describe_table ---------- */
  const named = {}; // name -> {ways, listedIn: [keys]}
  const truncated = {}; // table key -> N more
  const listedBy = {}; // table key -> [names]
  for (const [k, d] of Object.entries(T.describe)) {
    const s = d.definition_conflicts;
    if (!s) continue;
    listedBy[k] = [];
    for (const m of s.matchAll(/([A-Za-z_][\w]*) \((\d+) ways?\)/g)) {
      const n = m[1];
      (named[n] = named[n] || { ways: +m[2], listedIn: [] }).listedIn.push(k);
      listedBy[k].push(n);
    }
    const mm = s.match(/\+(\d+) more/);
    if (mm) truncated[k] = +mm[1];
  }

  /* ---------- per-name members ---------- */
  const explainBy = {};
  for (const e of L.explain) explainBy[e.column.table + "." + e.column.column] = e.lineage;
  const attrsByName = {};
  for (const [k, pr] of Object.entries(T.profiles)) for (const a of pr.attributes) (attrsByName[a.column] = attrsByName[a.column] || []).push({ k, a });
  const meaningsOf = (n) => (attrsByName[n] || []).filter((x) => x.a.meaning).map((x) => x.a.meaning);
  const distinct = (arr) => [...new Set(arr)];

  // Infer names hidden behind "+N more": a column of a truncated table, with 2+ distinct resolved
  // meanings, that no table with a complete (untruncated, non-assertion) list carries.
  const inferred = new Set();
  const complete = models.filter((k) => !isAssertion(k) && !truncated[k]);
  for (const k of Object.keys(truncated)) {
    for (const c of P.models[k].output_columns) {
      if (named[c] || inferred.has(c)) continue;
      if (distinct(meaningsOf(c)).length < 2) continue;
      if (complete.some((t) => P.models[t].output_columns.includes(c))) continue;
      inferred.add(c);
    }
  }
  const total = PC.counts.findings;
  const names = Object.keys(named).concat([...inferred]);
  const hiddenCount = Math.max(0, total - names.length);

  /* ---------- display + diff helpers ---------- */
  function pretty(meaning) {
    return String(meaning).replace(/monorail-sample\./g, "").replace(/\b(expr|agg):/g, "").replace(/\bconst:/g, "");
  }
  function tokens(s) {
    // A source column becomes two tokens, "col:dataset.table" and "col.column", so a shared column
    // name read from a different table highlights only the table.
    const out = [];
    for (const t of s.match(/col:[\w.-]+|'[^']*'|[A-Za-z_][\w.]*|\d+(?:\.\d+)?|\s+|./g) || []) {
      const m = t.match(/^col:(.+)\.(\w+)$/);
      if (m) out.push("col:" + m[1], "col." + m[2]);
      else out.push(t);
    }
    return out;
  }
  function lcsMask(a, b) {
    // a, b: token arrays (whitespace kept but not compared). Returns boolean[] for a: true = matched.
    const ai = [], bi = [];
    a.forEach((t, i) => { if (!/^\s+$/.test(t)) ai.push(i); });
    b.forEach((t, i) => { if (!/^\s+$/.test(t)) bi.push(i); });
    const n = ai.length, m = bi.length;
    const dp = Array.from({ length: n + 1 }, () => new Uint16Array(m + 1));
    for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--)
      dp[i][j] = a[ai[i]] === b[bi[j]] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
    const mask = a.map((t) => /^\s+$/.test(t));
    let i = 0, j = 0;
    while (i < n && j < m) {
      if (a[ai[i]] === b[bi[j]]) { mask[ai[i]] = true; i++; j++; }
      else if (dp[i + 1][j] >= dp[i][j + 1]) i++;
      else j++;
    }
    return { mask, score: dp[0][0] };
  }
  function renderFormula(toks, mask) {
    let html = "";
    toks.forEach((t, i) => {
      let inner = esc(t);
      if (t.startsWith("col:")) inner = '<span class="ref">' + esc(t.slice(4)) + "</span>";
      else if (t.startsWith("col.")) inner = '<span class="ref">.' + esc(t.slice(4)) + "</span>";
      else if (/^'/.test(t)) inner = '<span class="str">' + inner + "</span>";
      else if (/^[A-Z_]{2,}$/.test(t) && toks[i + 1] === "(") inner = '<span class="fn">' + inner + "</span>";
      html += mask && !mask[i] ? "<mark>" + inner + "</mark>" : inner;
    });
    return html;
  }

  /* ---------- classify ---------- */
  const GROUPS = [
    { id: "raw", title: "Raw column in one model, computed in another", desc: "One model passes a source column through; another aggregates or reshapes it under the same name. Sums of a daily value and the value itself are not interchangeable." },
    { id: "source", title: "Same shape, different source column", desc: "Each model passes a column straight through, but from a different source table. The name matches; the thing it measures does not." },
    { id: "inputs", title: "Different formula and different inputs", desc: "The definitions read different source columns and compute different things." },
    { id: "formula", title: "Same inputs, different formula", desc: "The definitions read the same source columns but aggregate or combine them differently, for example a daily ratio against a monthly ratio of sums." },
    { id: "union", title: "UNION of checks with different branches", desc: "Quality-check tables build these columns from UNION ALL branches; each table unions a different set of checks." },
    { id: "same", title: "Same resolved formula, still counted as different", desc: "KumoSQL reports these names as defined 2 ways, but the resolved formulas exported in the profiles are identical. The difference is outside the formula (row scope, filters or join path), so compare the filters under each model." },
    { id: "hidden", title: "Second definition not in this export", desc: "KumoSQL reports more than one definition, but only one model outputs the name, so the other definition cannot be shown here." },
  ];
  const colRefs = (m) => distinct((String(m).match(/col:[\w.-]+/g) || []).map((s) => s.replace(/monorail-sample\./, ""))).sort().join(",");
  function classify(members) {
    const known = distinct(members.filter((x) => x.a.meaning).map((x) => x.a.meaning));
    if (members.length < 2) return "hidden";
    if (known.length < 2) return "same";
    if (known.every((m) => /union\(/.test(m))) return "union";
    const raw = known.filter((m) => /^col:[\w.-]+$/.test(m));
    if (raw.length === known.length) return "source";
    if (raw.length) return "raw";
    if (distinct(known.map(colRefs)).length === 1) return "formula";
    return "inputs";
  }

  const cards = names.map((n) => {
    const members = (attrsByName[n] || []).slice().sort((x, y) => (isAssertion(x.k) - isAssertion(y.k)) || x.k.localeCompare(y.k));
    // definition groups by meaning; unresolved ones share one group
    const defs = [];
    for (const x of members) {
      const key = x.a.meaning || "\u0000unresolved";
      let d = defs.find((dd) => dd.key === key);
      if (!d) defs.push((d = { key, meaning: x.a.meaning, members: [] }));
      d.members.push(x);
    }
    defs.sort((a, b) => (!a.meaning) - (!b.meaning) || b.members.length - a.members.length);
    let letter = 0;
    defs.forEach((d) => { d.letter = d.meaning ? String.fromCharCode(65 + letter++) : "?"; d.toks = d.meaning ? tokens(pretty(d.meaning)) : null; });
    const knownDefs = defs.filter((d) => d.meaning);
    for (const d of knownDefs) {
      let best = null;
      for (const o of knownDefs) {
        if (o === d) continue;
        const r = lcsMask(d.toks, o.toks);
        if (!best || r.score > best.score) best = r;
      }
      d.mask = best ? best.mask : null;
    }
    return {
      name: n, ways: named[n] ? named[n].ways : null, inferred: inferred.has(n), listedIn: named[n] ? named[n].listedIn : [],
      members, defs, group: classify(members), unresolved: members.some((x) => !x.a.meaning),
    };
  });

  /* ---------- summary ---------- */
  $("#n-find").textContent = total;
  $("#answer").textContent = PC.answer + " " + (PC.groups[0] ? PC.groups[0].what + "." : "");
  $("#fix").innerHTML = "<b>Suggested fix.</b> " + esc(PC.groups[0] ? PC.groups[0].fix : "");
  for (const ex of (PC.groups[0] || {}).examples || []) $("#examples").append(el("li", null, ex));
  const nNamed = Object.keys(named).length;
  const recon = $("#recon");
  recon.setAttribute("aria-label", nNamed + " named, " + inferred.size + " inferred, " + hiddenCount + " not named, of " + total);
  const seg = (cls, n) => n ? recon.append(el("span", { class: cls, style: "flex:" + n }, String(n))) : null;
  seg("a", nNamed); seg("b", inferred.size); seg("c", hiddenCount);
  $("#rlegend").append(
    el("div", null, el("i", { style: "background:var(--ink-2)" }), nNamed + " named in describe_table lines"),
    el("div", null, el("i", { style: "background:var(--ink-3)" }), inferred.size + " inferred from a “+N more”: " + [...inferred].join(", ")),
    el("div", null, el("i", { style: "background:repeating-linear-gradient(135deg, var(--rule) 0 3px, var(--panel-2) 3px 6px);border:1px dashed var(--ink-3)" }),
      hiddenCount + " not named anywhere in the exported data"));
  $("#unknowns").textContent = "KumoSQL also says: " + PC.unknown.map((u) => u.what + " (" + u.reason.split(";")[0].split(":")[0] + ")").join("; ") + ".";

  /* ---------- filters ---------- */
  let active = "all";
  const chips = $("#chips");
  const counts = {};
  for (const c of cards) counts[c.group] = (counts[c.group] || 0) + 1;
  const SHORT = { raw: "Raw vs computed", source: "Different source", inputs: "Different inputs", formula: "Same inputs", union: "UNION branches", same: "Same formula", hidden: "Not visible" };
  function chip(id, label, n) {
    const b = el("button", { class: "btn", type: "button", "aria-pressed": id === active ? "true" : "false" }, label + " ", el("span", { class: "faint" }, String(n)));
    b.addEventListener("click", () => { active = id; chips.querySelectorAll("button").forEach((x) => x.setAttribute("aria-pressed", "false")); b.setAttribute("aria-pressed", "true"); render(); });
    chips.append(b);
  }
  chip("all", "All", cards.length);
  for (const g of GROUPS) if (counts[g.id]) chip(g.id, SHORT[g.id], counts[g.id]);
  $("#q").addEventListener("input", render);

  /* ---------- cards ---------- */
  function filterLines(lin) {
    const f = (lin && lin.filters) || [];
    if (!f.length) return el("div", { class: "flt" }, "no row conditions reach it");
    const shown = f.slice(0, 3);
    return el("div", { class: "flt" }, f.length + " row condition" + (f.length > 1 ? "s" : "") + ": ",
      shown.flatMap((x, i) => [i ? " · " : "", x.kind + (x.effect === "matches_only" ? " (outer)" : "") + " ", el("code", null, x.condition.length > 60 ? x.condition.slice(0, 58) + "…" : x.condition)]),
      f.length > 3 ? " · +" + (f.length - 3) + " more" : "");
  }
  function cardEl(c) {
    const nDefs = c.defs.filter((d) => d.meaning).length + (c.unresolved ? 1 : 0);
    const head = el("header", null,
      el("h3", null, c.name),
      el("span", { class: "meta" }, (c.ways ? c.ways + " ways reported" : "count not listed") + " · " + nDefs + " definition" + (nDefs === 1 ? "" : "s") + " visible in " + c.members.length + " table" + (c.members.length === 1 ? "" : "s")),
      c.inferred ? el("span", { class: "badge inf", title: "Not written out in any describe_table line; inferred from a '+N more'" }, "inferred") : null,
      c.unresolved ? el("span", { class: "badge warn" }, "partly unresolved") : null,
      c.ways && c.members.length && nDefs !== c.ways ? el("span", { class: "badge", title: "Number of distinct definitions on this card differs from the number KumoSQL reports" }, "count differs from report") : null);
    const defs = el("div", { class: "defs" });
    for (const d of c.defs) {
      const users = el("ul", { class: "users" });
      for (const x of d.members) {
        const lin = explainBy[x.k + "." + c.name];
        const tr = lin ? lin.transform : x.a.transform;
        users.append(el("li", null,
          el("div", { class: "tn" },
            el("span", { class: "dot", style: "background:" + Kumo.datasetColor(x.k) }),
            el("b", null, Kumo.short(x.k)),
            el("span", { class: "tchip", style: "background:" + Kumo.transformColor(tr) }, tr),
            isAssertion(x.k) ? el("span", { class: "listed" }, "assertion") : c.listedIn.includes(x.k) ? el("span", { class: "listed", title: "This table's describe_table line names the conflict" }, "✓ listed") : null),
          lin && lin.expression ? el("div", { class: "loc" }, lin.expression.length > 160 ? lin.expression.slice(0, 158) + "…" : lin.expression) : null,
          filterLines(lin)));
      }
      const users1 = d.members.length;
      defs.append(el("div", { class: "def" },
        el("div", { class: "tag" },
          el("span", { class: "letter", "aria-label": "Definition " + d.letter }, d.letter),
          el("span", { class: "label" }, d.meaning ? "Definition " + d.letter : "Unresolved"),
          el("span", { class: "faint small" }, users1 + " table" + (users1 === 1 ? "" : "s"))),
        d.meaning ? el("div", { class: "formula", html: renderFormula(d.toks, d.mask) }) :
          el("div", { class: "formula none" }, "KumoSQL could not resolve this column's meaning (" + (d.members[0].a.reason || "upstream is unresolved") + ")."),
        users));
    }
    return el("article", { class: "card", id: "c-" + c.name }, head, defs);
  }

  function render() {
    const q = $("#q").value.trim().toLowerCase();
    const host = $("#groups");
    host.textContent = "";
    let shown = 0;
    for (const g of GROUPS) {
      if (active !== "all" && active !== g.id) continue;
      const list = cards.filter((c) => c.group === g.id && (!q || c.name.includes(q) || c.members.some((x) => Kumo.short(x.k).toLowerCase().includes(q))))
        .sort((a, b) => (b.ways || 0) - (a.ways || 0) || a.name.localeCompare(b.name));
      if (!list.length) continue;
      shown += list.length;
      host.append(el("section", { class: "group" },
        el("h2", null, g.title, el("span", { class: "ct" }, list.length + " name" + (list.length === 1 ? "" : "s"))),
        el("p", null, g.desc),
        list.map(cardEl)));
    }
    if ((active === "all") && !q && hiddenCount) {
      host.append(el("section", { class: "group" },
        el("h2", null, "Not named in the export", el("span", { class: "ct" }, hiddenCount + " findings")),
        el("div", { class: "hidden2" }, hiddenCount + " of the " + total + " findings are counted by project_checks but never written out: they sit behind the “+N more” of " +
          Object.entries(truncated).map(([k, n]) => Kumo.short(k) + " (+" + n + ")").join(", ") +
          ". Running project_checks check=definition_conflicts, or find_existing term=NAME, against the project lists them in full.")));
    }
    if (!shown) host.append(el("div", { class: "empty" }, "No conflicts match “" + q + "”."));
  }
  render();
})();
