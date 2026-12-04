/* Example 15 · Unused columns. Data: KUMO.project, KUMO.lineage, KUMO.impact. No network requests. */
(function () {
  "use strict";
  const P = Kumo.project;
  const L = Kumo.data.lineage;
  const I = Kumo.data.impact;
  const el = Kumo.el;
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");

  // Who reads each "table.column" (from consumed_columns).
  const readers = {};
  for (const [m, cols] of Object.entries(L.consumed_columns || {})) {
    for (const c of cols) {
      const k = c.table + "." + c.column;
      (readers[k] = readers[k] || new Set()).add(m);
    }
  }
  const doc = (key, col) => {
    const d = (P.models[key] && P.models[key].columns_doc) || (P.sources[key] && P.sources[key].columns_doc) || {};
    return d[col] && d[col].description ? d[col].description : "";
  };

  // ---- model rows ---------------------------------------------------------
  const models = Object.keys(P.models).map((k) => {
    const cols = P.models[k].output_columns || [];
    const terminal = !!(I.tables[k] && I.tables[k].terminal);
    const dead = new Set(L.dead_columns[k] || []);
    return { key: k, cols, terminal, dead, used: cols.filter((c) => !dead.has(c)), unused: cols.filter((c) => dead.has(c)), impact: I.tables[k] };
  });
  const readModels = models.filter((m) => !m.terminal).sort((a, b) => b.unused.length - a.unused.length || b.unused.length / b.cols.length - a.unused.length / a.cols.length || Kumo.short(a.key).localeCompare(Kumo.short(b.key)));
  const termModels = models.filter((m) => m.terminal).sort((a, b) => b.cols.length - a.cols.length || Kumo.short(a.key).localeCompare(Kumo.short(b.key)));

  // ---- source rows --------------------------------------------------------
  const sources = Object.keys(P.sources).map((k) => {
    const cols = P.sources[k].columns || [];
    const used = cols.filter((c) => readers[k + "." + c]);
    const unused = cols.filter((c) => !readers[k + "." + c]);
    const tableRead = (P.downstream[k] || []).length > 0;
    return { key: k, cols, used, unused, tableRead };
  }).sort((a, b) => Number(a.tableRead) - Number(b.tableRead) || b.unused.length - a.unused.length || Kumo.short(a.key).localeCompare(Kumo.short(b.key)));

  // ---- tiles & caveat -----------------------------------------------------
  const sum = (arr, f) => arr.reduce((n, x) => n + f(x), 0);
  const rmCols = sum(readModels, (m) => m.cols.length), rmDead = sum(readModels, (m) => m.unused.length);
  const tmCols = sum(termModels, (m) => m.cols.length);
  const sCols = sum(sources, (s) => s.cols.length), sDead = sum(sources, (s) => s.unused.length);
  const sNone = sources.filter((s) => !s.tableRead);
  const tiles = document.getElementById("tiles");
  const tile = (n, of, l) => tiles.append(el("div", { class: "tile" }, el("div", { class: "n" }, String(n), of ? el("small", { text: " of " + of }) : null), el("div", { class: "l", text: l })));
  tile(rmDead, rmCols, "model columns nothing in the project reads, across the " + readModels.length + " models that something reads");
  tile(termModels.length, models.length, "models are terminal outputs: nothing reads them, " + tmCols + " columns of unknown use");
  tile(sDead, sCols, "declared source columns the project never reads");
  tile(sNone.length, sources.length, "declared sources nothing in the project reads at all");

  const anyImpact = Object.values(I.tables)[0];
  const cav = document.getElementById("caveat");
  cav.append(el("div", {},
    el("b", { text: "Unused here is not safe to delete. " }),
    "This is static analysis of the project's own SQL. Dashboards, notebooks, scheduled queries and other projects are invisible to it. KumoSQL says so on every impact result: ",
    el("q", { text: anyImpact ? anyImpact.safe_to_delete_note : "" }),
    " (safe_to_delete: " + (anyImpact ? anyImpact.safe_to_delete : "unknown") + ")"));

  // ---- legends ------------------------------------------------------------
  const sw = (cls, label) => el("span", {}, el("i", { class: "sq " + cls, "aria-hidden": "true" }), label);
  document.getElementById("legModels").append(sw("used", "read in the project"), sw("dead", "nothing in the project reads it"), sw("ext", "terminal output: readers unknown"));
  document.getElementById("legSources").append(sw("used", "read by a model"), sw("dead", "declared, never read"));

  // ---- tooltip ------------------------------------------------------------
  const tip = document.getElementById("tip");
  function showTip(e, key, col, kind) {
    tip.textContent = "";
    tip.append(el("div", {}, el("b", { text: col }), el("span", { class: "faint", text: "  " + Kumo.short(key) })));
    const d = doc(key, col);
    if (d) tip.append(el("div", { class: "d", text: d }));
    const rs = readers[key + "." + col];
    let txt;
    if (kind === "ext") txt = "Nothing in the project reads this model. Readers outside the project are unknown.";
    else if (rs && rs.size) txt = "Read by " + [...rs].map(Kumo.short).sort().join(", ");
    else txt = "Nothing in the project reads it.";
    tip.append(el("div", { class: "r", text: txt }));
    tip.hidden = false;
    moveTip(e);
  }
  function moveTip(e) {
    const tw = tip.offsetWidth, th = tip.offsetHeight;
    let x = e.clientX + 14, y = e.clientY + 14;
    if (x + tw > window.innerWidth - 8) x = e.clientX - tw - 14;
    if (y + th > window.innerHeight - 8) y = e.clientY - th - 14;
    tip.style.left = Math.max(8, x) + "px";
    tip.style.top = Math.max(8, y) + "px";
  }
  const hideTip = () => { tip.hidden = true; };

  // ---- rows ---------------------------------------------------------------
  let uid = 0;
  function waffle(key, used, unused, kind) {
    const w = el("span", { class: "waffle", "aria-hidden": "true" });
    const add = (c, cls) => {
      const sq = el("i", { class: "sq " + cls });
      sq.addEventListener("mouseenter", (e) => { sq.classList.add("hot"); showTip(e, key, c, cls); });
      sq.addEventListener("mousemove", moveTip);
      sq.addEventListener("mouseleave", () => { sq.classList.remove("hot"); hideTip(); });
      w.append(sq);
    };
    if (kind === "ext") used.forEach((c) => add(c, "ext"));
    else { used.forEach((c) => add(c, "used")); unused.forEach((c) => add(c, "dead")); }
    return w;
  }
  function colList(key, cols, withReaders) {
    const ul = el("ul", {});
    for (const c of cols) {
      const li = el("li", {}, el("code", { text: c }));
      const d = doc(key, c);
      if (withReaders) {
        const rs = readers[key + "." + c];
        if (rs && rs.size) li.append(el("span", { class: "d", text: " → " + [...rs].map(Kumo.short).sort().join(", ") }));
      } else if (d) li.append(el("span", { class: "d", text: " " + d }));
      ul.append(li);
    }
    return ul;
  }

  function row(container, item, opts) {
    const id = "d" + ++uid;
    const nm = el("span", { class: "nm" }, el("span", { class: "chev", text: "▶" }),
      el("span", { class: "txt" }, el("span", { class: "ds", text: Kumo.dataset(item.key) + "." }), Kumo.table(item.key)));
    if (opts.badge) nm.append(el("span", { class: "badge", text: opts.badge }));
    const cnt = el("span", { class: "cnt" });
    if (opts.kind === "ext") cnt.append(el("b", { text: item.cols.length }), " columns");
    else if (!item.cols.length) cnt.append("no columns declared");
    else cnt.append(el("b", { text: item.unused.length }), " of " + item.cols.length + " unread");
    const btn = el("button", { type: "button", class: "row", "aria-expanded": "false", "aria-controls": id, title: Kumo.short(item.key) },
      nm, opts.kind === "ext" ? waffle(item.key, item.cols, [], "ext") : waffle(item.key, item.used, item.unused), cnt);
    const det = el("div", { class: "detail", id, hidden: true });
    btn.addEventListener("click", () => {
      const open = btn.getAttribute("aria-expanded") !== "true";
      btn.setAttribute("aria-expanded", String(open));
      det.hidden = !open;
      if (open && !det.childNodes.length) opts.fill(det, item);
    });
    container.append(btn, det);
  }

  const mBox = document.getElementById("models");
  mBox.append(el("div", { class: "grp" }, el("h3", { text: "Read inside the project" }), el("span", { class: "faint", text: plural(readModels.length, "model") + " · unused columns from dead_columns" })));
  for (const m of readModels) {
    row(mBox, m, { fill: (det, it) => {
      if (it.unused.length) { det.append(el("h4", { text: "Nothing in the project reads" }), colList(it.key, it.unused, false)); }
      else det.append(el("p", { text: "Every output column is read by another model." }));
      det.append(el("h4", { text: "Read by" }), colList(it.key, it.used, true));
      det.append(el("p", { class: "note faint", text: "Defined in " + P.models[it.key].path + "." }));
    } });
  }
  mBox.append(el("div", { class: "grp" }, el("h3", { text: "Terminal outputs" }), el("span", { class: "faint", text: plural(termModels.length, "model") + " nothing in the project reads" })));
  for (const m of termModels) {
    row(mBox, m, { kind: "ext", badge: P.models[m.key].kind === "assertion" ? "assertion" : "terminal", fill: (det, it) => {
      det.append(el("p", { text: P.models[it.key].kind === "assertion"
        ? "An assertion: Dataform runs it as a check, so nothing reading it is expected."
        : "Nothing in the project reads this " + P.models[it.key].kind + ". It is an output: its columns may feed dashboards or queries outside the project, which static analysis cannot see." }));
      if (it.impact && it.impact.incomplete_reasons && it.impact.incomplete_reasons.length) {
        det.append(el("p", { class: "note" }, "KumoSQL, dropping it: ", el("code", { text: "complete: " + it.impact.complete }), " · ",
          el("code", { text: it.impact.incomplete_reasons.join(", ") })));
      }
      det.append(el("h4", { text: "Columns" }), colList(it.key, it.cols, false));
      det.append(el("p", { class: "note faint", text: "Defined in " + P.models[it.key].path + "." }));
    } });
  }

  const sBox = document.getElementById("sources");
  const sRead = sources.filter((s) => s.tableRead);
  sBox.append(el("div", { class: "grp" }, el("h3", { text: "Sources nothing reads" }), el("span", { class: "faint", text: plural(sNone.length, "source") + " · declared but no model reads the table" })));
  for (const s of sNone) {
    row(sBox, s, { badge: "unread", fill: (det, it) => {
      det.append(el("p", { text: "No model reads this source, so every declared column is unread. The declaration may be kept for documentation or for readers outside the project." }));
      det.append(el("h4", { text: "Declared columns" }), colList(it.key, it.cols, false));
    } });
  }
  sBox.append(el("div", { class: "grp" }, el("h3", { text: "Sources the project reads" }), el("span", { class: "faint", text: plural(sRead.length, "source") })));
  for (const s of sRead.sort((a, b) => b.unused.length - a.unused.length || Kumo.short(a.key).localeCompare(Kumo.short(b.key)))) {
    row(sBox, s, { fill: (det, it) => {
      if (it.unused.length) det.append(el("h4", { text: "Declared, never read" }), colList(it.key, it.unused, false));
      else det.append(el("p", { text: "Every declared column is read." }));
      det.append(el("h4", { text: "Read by" }), colList(it.key, it.used, true));
    } });
  }

  // consumed_columns entries that name columns the declarations do not list: show, don't hide.
  const undeclared = [];
  for (const [m, cols] of Object.entries(L.consumed_columns || {})) {
    for (const c of cols) {
      const s = P.sources[c.table];
      if (s && !(s.columns || []).includes(c.column)) undeclared.push({ m, t: c.table, c: c.column });
    }
  }
  const seen = new Set();
  const uniq = undeclared.filter((u) => { const k = u.m + "|" + u.t + "|" + u.c; if (seen.has(k)) return false; seen.add(k); return true; });
  const gap = document.getElementById("gap");
  const gapNote = document.getElementById("gapNote");
  if (uniq.length) {
    gap.append(el("summary", { text: "consumed_columns also names " + plural(uniq.length, "column") + " that the source declarations do not list" }));
    gap.append(el("p", { style: "margin-top:8px", text: "These do not change the counts above, which only cover declared columns. Most look like unqualified column names in a join attributed to the wrong table (for example incidents' severity attributed to cta_gtfs.routes), or a date part such as MONTH read as a column." }));
    const ul = el("ul", {});
    for (const u of uniq) ul.append(el("li", {}, el("code", { text: Kumo.short(u.t) + "." + u.c }), el("span", { class: "faint", text: " in " + Kumo.short(u.m) })));
    gap.append(ul);
    gapNote.innerHTML = "<b>A gap in the data:</b> <code>consumed_columns</code> contains " + uniq.length + " reads of columns that the source declarations do not list, such as <code>MONTH</code> (a date part) or a column of <code>service_ops.incidents</code> attributed to the joined <code>cta_gtfs.routes</code>. The page lists them under the sources and leaves them out of the counts.";
  } else {
    gap.remove();
    gapNote.remove();
  }
})();
