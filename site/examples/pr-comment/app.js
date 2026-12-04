/* Example 13 · Pull request comment. Data: KUMO.project, KUMO.impact. No network requests. */
(function () {
  "use strict";
  const P = Kumo.project;
  const I = Kumo.data.impact;
  const el = Kumo.el, svg = Kumo.svg;

  const SEV = {
    breaks: { label: "Breaks", emoji: "🔴", means: "The model stops working." },
    breaks_indirectly: { label: "Breaks indirectly", emoji: "🟣", means: "It reads a model that breaks." },
    changes_values: { label: "Changes values", emoji: "🟠", means: "An output column is computed from the changed expression." },
    may_change_behavior: { label: "May change behavior", emoji: "⚪", means: "The column is only used in a filter, join, grouping or ordering: rows may change." },
  };
  const ORDER = ["breaks", "breaks_indirectly", "changes_values", "may_change_behavior"];
  const RANK = { breaks: 4, breaks_indirectly: 3, changes_values: 2, may_change_behavior: 1 };
  const shortText = (s) => String(s).replace(/monorail-sample\.([A-Za-z0-9_]+?)(?:_company_dev)?\./g, "$1.");
  const plural = (n, one, many) => n + " " + (n === 1 ? one : many || one + "s");

  // Scenarios: the change is hypothetical, the impact record is real.
  const SCENARIOS = [
    {
      id: "finance-col", num: 214, kind: "drop_column",
      table: "monorail-sample.finance.supplier_invoices", column: "amount_usd",
      title: "Stop reading supplier_invoices.amount_usd",
      desc: "Finance is retiring the USD amount column on the supplier invoices feed in favour of a currency-aware amount. This PR removes it from the source declaration.",
      metaText: "edits the source declaration of finance.supplier_invoices",
    },
    {
      id: "staging-expr", num: 221, kind: "change_expression",
      table: "monorail-sample.cta_staging_company_dev.dim_rail_station", column: "station_id",
      title: "Derive dim_rail_station.station_id from the parent station",
      desc: "Changes how station_id is computed in the rail station dimension. The column keeps its name and type; its values change.",
    },
    {
      id: "drop-model", num: 230, kind: "drop_table",
      table: "monorail-sample.finance_reporting_company_dev.department_cost_monthly",
      title: "Remove department_cost_monthly",
      desc: "Deletes the monthly department cost model. Its logic is being folded into budget_variance.",
    },
    {
      id: "drop-terminal", num: 236, kind: "drop_table",
      table: "monorail-sample.ops_reporting_company_dev.incident_summary",
      title: "Delete the unused incident_summary table",
      desc: "Nothing in the project reads incident_summary, so this PR removes it.",
    },
  ];
  for (const s of SCENARIOS) {
    s.impact = s.kind === "drop_table" ? I.tables[s.table] : (I.columns[s.table + "." + s.column] || {})[s.kind];
    s.target = s.column ? Kumo.short(s.table) + "." + s.column : Kumo.short(s.table);
    if (s.kind === "drop_table" && P.models[s.table]) s.files = [P.models[s.table].path];
    if (s.kind === "change_expression" && P.models[s.table]) s.files = [P.models[s.table].path];
  }
  const live = SCENARIOS.filter((s) => s.impact);

  // ---- Markdown -----------------------------------------------------------
  const changePhrase = (s) => ({
    drop_column: "drop column `" + s.target + "`",
    change_expression: "change the expression of `" + s.target + "`",
    drop_table: "drop " + (Kumo.isSource(s.table) ? "source" : P.models[s.table] ? P.models[s.table].kind : "table") + " `" + s.target + "`",
  }[s.kind]);
  const cell = (t) => String(t).replace(/\|/g, "\\|").replace(/\n/g, " ");

  function markdown(s) {
    const ci = s.impact;
    const A = [...ci.affected].sort((x, y) => x.distance - y.distance || RANK[y.severity] - RANK[x.severity] || Kumo.short(x.model).localeCompare(Kumo.short(y.model)));
    const n = {};
    for (const a of A) n[a.severity] = (n[a.severity] || 0) + 1;
    const maxD = A.reduce((m, a) => Math.max(m, a.distance), 0);
    const L = [];
    L.push("## KumoSQL change impact");
    L.push("");
    L.push("**Change:** " + changePhrase(s));
    if (!A.length) {
      L.push("**Result:** no model in this project reads it.");
    } else {
      const bits = ORDER.filter((k) => n[k]).map((k) => n[k] + " " + SEV[k].label.toLowerCase());
      L.push("**Result:** " + plural(A.length, "model") + " affected (" + bits.join(", ") + "), up to " + plural(maxD, "step") + " downstream.");
    }
    L.push("");
    if (A.length) {
      L.push("| Severity | Models | What it means |");
      L.push("| --- | ---: | --- |");
      for (const k of ORDER) if (n[k]) L.push("| " + SEV[k].emoji + " " + SEV[k].label + " | " + n[k] + " | " + SEV[k].means + " |");
      L.push("");
      L.push("### Affected models");
      L.push("");
      L.push("| | Model and path | Distance | Why |");
      L.push("| --- | --- | ---: | --- |");
      for (const a of A) {
        const path = a.path.map((k) => Kumo.short(k)).join(" → ");
        const why = a.reasons.map(shortText).join("; ") + (a.columns.length ? " (columns: " + a.columns.map((c) => "`" + c + "`").join(", ") + ")" : "");
        L.push("| " + SEV[a.severity].emoji + " | `" + Kumo.short(a.model) + "`<br><sub>" + cell(path) + "</sub> | " + a.distance + " | " + cell(why) + " |");
      }
      L.push("");
    }
    if (!ci.complete && ci.incomplete_reasons.length) {
      L.push("**Incomplete:** " + ci.incomplete_reasons.map((r) => r.replace(/_/g, " ")).join("; ") + ".");
      if (ci.terminal) L.push("Nothing in the project reads this model, so it is a terminal output. Dashboards, scheduled queries or other projects may still read it.");
      L.push("");
    }
    L.push("> [!WARNING]");
    L.push("> **safe_to_delete: " + ci.safe_to_delete + ".** " + ci.safe_to_delete_note);
    L.push("");
    L.push("<sub>KumoSQL " + (P.kumosql_version || "") + " · static analysis of this repository's SQL on the CI runner. No warehouse was queried.</sub>");
    return L.join("\n");
  }

  // ---- tiny renderer for exactly the Markdown above -------------------------
  function inline(t) {
    let h = Kumo.esc(t);
    h = h.replace(/&lt;sub&gt;([\s\S]*?)&lt;\/sub&gt;/g, "<sub>$1</sub>").replace(/&lt;br&gt;/g, "<br>");
    h = h.replace(/`([^`]+)`/g, (m, c) => "<code>" + c + "</code>");
    h = h.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
    return h;
  }
  function splitRow(line) {
    const cells = [];
    let cur = "", inCode = false;
    const body = line.trim().replace(/^\|/, "").replace(/\|$/, "");
    for (let i = 0; i < body.length; i++) {
      const ch = body[i];
      if (ch === "\\" && body[i + 1] === "|") { cur += "|"; i++; continue; }
      if (ch === "`") inCode = !inCode;
      if (ch === "|" && !inCode) { cells.push(cur.trim()); cur = ""; continue; }
      cur += ch;
    }
    cells.push(cur.trim());
    return cells;
  }
  function render(md) {
    const lines = md.split("\n");
    const out = [];
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (!line.trim()) { i++; continue; }
      let m;
      if ((m = line.match(/^(#{2,3}) (.*)$/))) { out.push(`<h${m[1].length}>${inline(m[2])}</h${m[1].length}>`); i++; continue; }
      if (line.startsWith("|")) {
        const rows = [];
        while (i < lines.length && lines[i].startsWith("|")) rows.push(lines[i++]);
        const head = splitRow(rows[0]);
        const align = splitRow(rows[1]).map((a) => (/:$/.test(a) ? "r" : ""));
        let h = "<table><thead><tr>" + head.map((c, j) => `<th class="${align[j]}">${inline(c)}</th>`).join("") + "</tr></thead><tbody>";
        for (const r of rows.slice(2)) h += "<tr>" + splitRow(r).map((c, j) => `<td class="${align[j] || ""}">${inline(c)}</td>`).join("") + "</tr>";
        out.push('<div class="tablewrap">' + h + "</tbody></table></div>");
        continue;
      }
      if (line.startsWith(">")) {
        const q = [];
        while (i < lines.length && lines[i].startsWith(">")) q.push(lines[i++].replace(/^> ?/, ""));
        const am = q[0].match(/^\[!(\w+)\]$/);
        if (am) out.push(`<div class="alert" role="note"><span class="at">${am[1][0] + am[1].slice(1).toLowerCase()}</span>${q.slice(1).map(inline).join("<br>")}</div>`);
        else out.push(`<blockquote>${q.map(inline).join("<br>")}</blockquote>`);
        continue;
      }
      const para = [];
      while (i < lines.length && lines[i].trim() && !/^(#|\||>)/.test(lines[i])) para.push(lines[i++]);
      out.push("<p>" + para.map(inline).join("<br>") + "</p>"); // GitHub comments keep single line breaks
    }
    return out.join("\n");
  }

  // ---- UI -----------------------------------------------------------------
  function glyph(sev) {
    const c = Kumo.severityColor(sev);
    let m;
    if (sev === "breaks") m = svg("circle", { r: 5, fill: c });
    else if (sev === "changes_values") m = svg("path", { d: "M0 -6L6 0L0 6L-6 0Z", fill: c });
    else if (sev === "breaks_indirectly") m = svg("g", {}, svg("circle", { r: 4, fill: "none", stroke: c, "stroke-width": 2 }), svg("circle", { r: 1.9, fill: c }));
    else m = svg("circle", { r: 4, fill: "none", stroke: c, "stroke-width": 2 });
    return svg("svg", { width: 13, height: 13, viewBox: "-7 -7 14 14", "aria-hidden": "true" }, m);
  }

  const state = { id: live[0].id, view: "rendered" };
  const nav = document.getElementById("scen");
  for (const s of live) {
    const n = {};
    for (const a of s.impact.affected) n[a.severity] = (n[a.severity] || 0) + 1;
    const counts = el("span", { class: "c" });
    if (!s.impact.affected.length) counts.append(el("span", { text: "No models affected · result incomplete" }));
    for (const k of ORDER) if (n[k]) counts.append(el("span", {}, glyph(k), n[k] + " " + SEV[k].label.toLowerCase()));
    const b = el("button", { type: "button", "data-id": s.id, onclick: () => { state.id = s.id; update(); } },
      el("span", { class: "t", text: s.title }),
      el("span", { class: "k", text: changePhrase(s).replace(/`/g, "") }),
      counts);
    nav.append(b);
  }

  const tabR = document.getElementById("tabRendered"), tabS = document.getElementById("tabSource");
  const viewR = document.getElementById("viewRendered"), viewS = document.getElementById("viewSource");
  function setView(v) {
    state.view = v;
    tabR.setAttribute("aria-selected", String(v === "rendered"));
    tabS.setAttribute("aria-selected", String(v === "source"));
    viewR.hidden = v !== "rendered";
    viewS.hidden = v !== "source";
  }
  tabR.addEventListener("click", () => setView("rendered"));
  tabS.addEventListener("click", () => setView("source"));
  [tabR, tabS].forEach((t) => t.addEventListener("keydown", (e) => {
    if (e.key === "ArrowRight" || e.key === "ArrowLeft") { const o = t === tabR ? tabS : tabR; o.focus(); o.click(); e.preventDefault(); }
  }));

  const copyBtn = document.getElementById("copy");
  copyBtn.addEventListener("click", async () => {
    const text = viewS.textContent;
    let ok = false;
    try { await navigator.clipboard.writeText(text); ok = true; } catch (e) {
      const ta = el("textarea", { style: "position:fixed;left:-9999px" });
      ta.value = text;
      document.body.append(ta);
      ta.select();
      try { ok = document.execCommand("copy"); } catch (e2) { ok = false; }
      ta.remove();
    }
    copyBtn.textContent = ok ? "Copied" : "Copy failed: select the Markdown tab";
    copyBtn.classList.toggle("done", ok);
    setTimeout(() => { copyBtn.textContent = "Copy Markdown"; copyBtn.classList.remove("done"); }, 1800);
  });

  function update() {
    const s = live.find((x) => x.id === state.id) || live[0];
    nav.querySelectorAll("button").forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.id === s.id)));
    const title = document.getElementById("prTitle");
    title.textContent = "";
    title.append(s.title + " ", el("span", { class: "num", text: "#" + s.num }));
    const meta = document.getElementById("prMeta");
    meta.textContent = "";
    meta.append(el("span", { class: "hyp", text: "Hypothetical PR" }));
    for (const f of s.files || []) meta.append(el("span", {}, "changes ", el("code", { text: f })));
    if (s.metaText) meta.append(el("span", { text: s.metaText }));
    document.getElementById("prDesc").textContent = s.desc + " (Illustrative description.)";
    const md = markdown(s);
    viewS.textContent = md;
    viewR.innerHTML = render(md);
  }

  setView("rendered");
  update();
})();
