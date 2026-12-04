/* Example 24: Annotated SQL. */
(function () {
  "use strict";
  const K = Kumo.data, P = Kumo.project, L = K.lineage;
  const el = Kumo.el, esc = Kumo.esc;
  const $ = (s) => document.querySelector(s);
  const modelKeys = Object.keys(P.models).sort((a, b) => Kumo.layer(a) - Kumo.layer(b) || a.localeCompare(b));
  const explain = {};
  for (const e of L.explain) explain[e.column.table + "." + e.column.column] = e.lineage;

  const KW = new Set(("SELECT FROM WHERE JOIN LEFT RIGHT FULL OUTER INNER CROSS ON USING GROUP BY ORDER HAVING QUALIFY WITH AS AND OR NOT IN IS NULL " +
    "CASE WHEN THEN ELSE END DISTINCT UNION ALL EXISTS LIMIT OVER PARTITION ROWS RANGE BETWEEN UNBOUNDED PRECEDING FOLLOWING CURRENT ROW UNNEST " +
    "STRUCT ARRAY TRUE FALSE INTERVAL ASC DESC NULLS FIRST LAST LIKE OFFSET ORDINAL WINDOW EXCEPT REPLACE INTERSECT IGNORE RESPECT FOR SYSTEM_TIME OF").split(" "));
  const KIND_LETTER = { where: "W", join: "J", having: "H", qualify: "Q", exists: "E", in_subquery: "I" };
  const EFFECT = {
    limits_rows: "Rows that fail it are dropped.",
    matches_only: "Outer join: it only decides which rows match. Unmatched rows stay, with NULLs on the other side.",
    excludes_rows: "Rows that match it are excluded.",
    feeds_value: "It feeds a value, not the row set.",
  };

  /* ---------- tokenizer ---------- */
  function configEnd(text) {
    const m = text.match(/^\s*config\s*\{/);
    if (!m) return 0;
    let depth = 0, i = m[0].length - 1, q = null;
    for (; i < text.length; i++) {
      const c = text[i];
      if (q) { if (c === "\\") i++; else if (c === q) q = null; continue; }
      if (c === '"' || c === "'" || c === "`") q = c;
      else if (c === "{") depth++;
      else if (c === "}" && --depth === 0) return i + 1;
    }
    return text.length;
  }
  function tokenize(text) {
    const toks = [];
    const cfgEnd = configEnd(text);
    // config block: JS-ish
    const cre = /("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')|(\/\/[^\n]*)|([A-Za-z_$][\w$]*)(?=\s*:)|([A-Za-z_$][\w$]*)|(\d+)|(\s+)|([\s\S])/g;
    let m;
    cre.lastIndex = 0;
    const cfg = text.slice(0, cfgEnd);
    while ((m = cre.exec(cfg))) {
      const t = m[0];
      toks.push({ t, start: m.index, cls: m[1] ? "str" : m[2] ? "com" : m[3] ? "key" : m[4] ? (t === "config" ? "kw" : "") : m[5] ? "num" : "", cfg: true, ws: !!m[6] });
    }
    // SQL
    let i = cfgEnd;
    const re = /(--[^\n]*|#[^\n]*)|(\/\*[\s\S]*?\*\/)|('(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*")|(`[^`]*`)|(\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|([A-Za-z_][\w]*)|(\s+)|(\$\{)|([\s\S])/y;
    while (i < text.length) {
      re.lastIndex = i;
      m = re.exec(text);
      if (!m) break;
      if (m[8]) { // ${ ... } with balanced braces
        let depth = 1, j = i + 2;
        while (j < text.length && depth) { if (text[j] === "{") depth++; else if (text[j] === "}") depth--; j++; }
        const t = text.slice(i, j);
        const r = t.match(/^\$\{\s*ref\(\s*(?:"([^"]*)"|'([^']*)')\s*(?:,\s*(?:"([^"]*)"|'([^']*)'))?\s*\)\s*\}$/);
        toks.push({ t, start: i, cls: r ? "ref" : "tpl", ref: r ? (r[3] || r[4] ? [r[1] || r[2], r[3] || r[4]] : [null, r[1] || r[2]]) : null });
        i = j;
        continue;
      }
      const t = m[0];
      let cls = "";
      if (m[1] || m[2]) cls = "com";
      else if (m[3]) cls = "str";
      else if (m[4]) cls = "bt";
      else if (m[5]) cls = "num";
      else if (m[6]) cls = KW.has(t.toUpperCase()) ? "kw" : "id";
      toks.push({ t, start: i, cls, ws: !!m[7], com: !!(m[1] || m[2]) });
      i += t.length;
    }
    // functions: identifier (or keyword such as IF/ARRAY) directly followed by "("
    for (let k = 0; k < toks.length - 1; k++) {
      const a = toks[k];
      if (a.cfg || toks[k + 1].t !== "(") continue;
      if (a.cls === "id" || (a.cls === "kw" && /^(IF|REPLACE)$/i.test(a.t))) a.cls = "fn";
    }
    return toks;
  }

  /* ---------- find output column aliases in top-level select lists ---------- */
  function linkAliases(toks, outputs) {
    const sig = toks.filter((t) => !t.cfg && !t.ws && !t.com);
    let depth = 0;
    const out = new Set(outputs);
    for (let k = 0; k < sig.length; k++) {
      const t = sig[k];
      if (t.t === "(") { depth++; continue; }
      if (t.t === ")") { depth--; continue; }
      if (depth !== 0 || !(t.cls === "kw" && t.t.toUpperCase() === "SELECT")) continue;
      // walk the select list
      let j = k + 1;
      while (sig[j] && sig[j].cls === "kw" && /^(DISTINCT|ALL)$/i.test(sig[j].t)) j++;
      let d = 0, item = [];
      const flush = () => {
        if (!item.length) return;
        let alias = null;
        for (let q = item.length - 2; q >= 0; q--) if (item[q].d === 0 && item[q].tok.cls === "kw" && item[q].tok.t.toUpperCase() === "AS") { alias = item[q + 1].tok; break; }
        const lastTok = item[item.length - 1].tok;
        if (lastTok.t === "*") { lastTok.star = true; item = []; return; }
        if (!alias) {
          const last = lastTok;
          if (last.cls === "id" || last.cls === "bt") alias = last;
        }
        if (alias) {
          const name = alias.t.replace(/`/g, "");
          if (out.has(name)) { alias.alias = name; }
        }
        item = [];
      };
      for (; j < sig.length; j++) {
        const s = sig[j];
        if (s.t === "(") d++;
        else if (s.t === ")") { if (d === 0) break; d--; }
        if (d === 0 && s.cls === "kw" && /^(FROM|WHERE|UNION|GROUP|ORDER|LIMIT|QUALIFY|HAVING|WINDOW|EXCEPT|INTERSECT)$/i.test(s.t)) break;
        if (d === 0 && s.t === ",") { flush(); continue; }
        item.push({ tok: s, d: s.t === "(" ? d - 1 : d });
      }
      flush();
      k = j - 1;
    }
  }

  /* ---------- locate filter conditions ---------- */
  function locateFilters(text, rows) {
    const idx = [], flat = [];
    for (let i = 0; i < text.length; i++) if (!/\s/.test(text[i])) { idx.push(i); flat.push(text[i].toLowerCase()); }
    const hay = flat.join("");
    const used = {};
    return rows.map((r) => {
      let needle = r.condition.replace(/\s+/g, "").toLowerCase();
      let pos = -1, len = needle.length;
      const from = used[needle] || 0;
      pos = hay.indexOf(needle, from);
      if (pos < 0) {
        const cut = r.condition.split("`")[0].replace(/\s+/g, "").toLowerCase();
        if (cut.length >= 12) { pos = hay.indexOf(cut, used[cut] || 0); len = cut.length; needle = cut; }
      }
      if (pos < 0) return { row: r, start: -1, end: -1 };
      used[needle] = pos + 1;
      return { row: r, start: idx[pos], end: idx[pos + len - 1] };
    });
  }

  /* ---------- resolve ref() ---------- */
  function resolveRef(ref) {
    const [ds, tb] = ref;
    const all = Object.keys(P.models).concat(Object.keys(P.sources));
    return all.find((k) => Kumo.table(k) === tb && (!ds || Kumo.dataset(k) === ds)) || all.find((k) => Kumo.table(k) === tb) || null;
  }

  /* ---------- tooltip ---------- */
  const tip = el("div", { class: "tooltip", role: "tooltip" });
  tip.hidden = true;
  document.body.append(tip);
  function place(x, y) {
    const r = tip.getBoundingClientRect();
    let left = x + 14, top = y + 16;
    if (left + r.width > innerWidth - 8) left = Math.max(8, x - r.width - 14);
    if (top + r.height > innerHeight - 8) top = Math.max(8, y - r.height - 12);
    tip.style.left = left + "px"; tip.style.top = top + "px";
  }

  /* ---------- state + render ---------- */
  const sel = $("#model");
  const by = {};
  for (const k of modelKeys) (by[Kumo.dataset(k)] = by[Kumo.dataset(k)] || []).push(k);
  for (const [ds, ks] of Object.entries(by)) sel.append(el("optgroup", { label: ds }, ks.map((k) => el("option", { value: k }, Kumo.table(k) + " (" + P.models[k].kind + ")"))));

  let cur = null, curCol = null, curFilter = null, located = [], history = [];
  const legend = $("#legend");
  const mkEl = (letter, effect) => el("span", { class: "mk " + (effect === "matches_only" ? "outer" : effect === "feeds_value" ? "value" : ""), "aria-hidden": "true" }, letter);
  legend.append(
    el("span", null, el("span", { class: "alias", style: "--tc:var(--t-agg);cursor:default" }, "alias"), "output column (underline = transform)"),
    el("span", null, el("span", { class: "ref", style: "--dc:var(--ds-1);cursor:default" }, "ref()"), "upstream model"),
    el("span", null, el("span", { class: "ref src-ref", style: "--dc:var(--ds-1);cursor:default" }, "ref()"), "declared source"),
    el("span", null, mkEl("W", "limits_rows"), mkEl("J", "limits_rows"), "drops rows"),
    el("span", null, mkEl("J", "matches_only"), "outer join, keeps unmatched rows"),
    el("span", null, el("span", { class: "star", style: "cursor:default" }, "*"), "SELECT * (hover for its columns)"),
    el("span", { class: "faint" }, "W where · J join · E exists · H having · Q qualify"));

  function open(k, col, push) {
    if (push && cur && cur !== k) history.push(cur);
    cur = k;
    curCol = col || null;
    curFilter = null;
    sel.value = k;
    try { window.history.replaceState(null, "", "#" + encodeURIComponent(Kumo.short(k) + (curCol ? "." + curCol : ""))); } catch (e) { /* file:// */ }
    renderCode();
    renderInspector();
    if (curCol) revealCol(curCol);
  }

  function revealCol(col) {
    // Scroll the code box (not the page, not sideways) so the column's last alias is in view.
    const box = document.querySelector(".code");
    const all = document.querySelectorAll('.alias[data-col="' + CSS.escape(col) + '"]');
    const a = all[all.length - 1];
    if (!a || box.scrollHeight <= box.clientHeight) return;
    const top = a.getBoundingClientRect().top - box.getBoundingClientRect().top + box.scrollTop;
    if (top < box.scrollTop + 40 || top > box.scrollTop + box.clientHeight - 40) box.scrollTop = Math.max(0, top - box.clientHeight / 2);
  }

  function renderCode() {
    const m = P.models[cur];
    const text = m.raw_text;
    const toks = tokenize(text);
    linkAliases(toks, m.output_columns);
    const rows = (L.model_filters[cur] || { rows: [] }).rows;
    located = locateFilters(text, rows);
    // line starts
    const starts = [0];
    for (let i = 0; i < text.length; i++) if (text[i] === "\n") starts.push(i + 1);
    const lineOf = (off) => { let lo = 0, hi = starts.length - 1; while (lo < hi) { const mid = (lo + hi + 1) >> 1; if (starts[mid] <= off) lo = mid; else hi = mid - 1; } return lo; };
    const marks = starts.map(() => []);
    const condLines = starts.map(() => []);
    located.forEach((f, i) => {
      if (f.start < 0) return;
      const a = lineOf(f.start), b = lineOf(f.end);
      marks[a].push(i);
      for (let l = a; l <= b; l++) condLines[l].push(i);
    });
    // build line html
    const html = starts.map(() => "");
    let line = 0;
    const cfgEnd = configEnd(text);
    for (const t of toks) {
      const parts = t.t.split("\n");
      parts.forEach((p, pi) => {
        if (pi > 0) line++;
        if (!p) return;
        let open = "", close = "";
        if (t.alias) {
          const lin = explain[cur + "." + t.alias];
          open = '<span class="alias" tabindex="0" role="button" data-col="' + esc(t.alias) + '" style="--tc:' + Kumo.transformColor(lin ? lin.transform : "unknown") + '" aria-label="Output column ' + esc(t.alias) + '">';
          close = "</span>";
        } else if (t.ref) {
          const key = resolveRef(t.ref);
          const src = key && P.sources[key];
          open = '<span class="ref' + (src ? " src-ref" : "") + '" tabindex="0" role="link" data-ref="' + esc(key || "") + '" style="--dc:' + (key ? Kumo.datasetColor(key) : "var(--ink-3)") + '">';
          close = "</span>";
        } else if (t.star) {
          open = '<span class="star" tabindex="0" role="button" aria-label="SELECT star: columns passed through from the input">'; close = "</span>";
        } else if (t.cls && t.cls !== "id") { open = '<span class="' + t.cls + '">'; close = "</span>"; }
        html[line] += open + esc(p) + close;
      });
    }
    const host = $("#lines");
    host.textContent = "";
    const frag = document.createDocumentFragment();
    starts.forEach((s, l) => {
      const gut = el("span", { class: "gut" });
      for (const i of marks[l]) {
        const r = located[i].row;
        const b = el("span", { class: "mk " + (r.effect === "matches_only" ? "outer" : r.effect === "feeds_value" ? "value" : ""), tabindex: "0", role: "button",
          "data-f": i, "aria-label": r.kind + " condition, " + r.effect.replace(/_/g, " ") + ": " + r.condition }, KIND_LETTER[r.kind] || "?");
        gut.append(b);
      }
      const cls = "row" + (s < cfgEnd ? " cfg" : "") + (condLines[l].length ? " cond" : "");
      frag.append(el("div", { class: cls, "data-l": l }, gut, el("span", { class: "ln" }, String(l + 1)), el("span", { class: "src", html: html[l] || " " })));
    });
    host.append(frag);
    host._condLines = condLines;
    $("#path").textContent = m.path;
    const aliases = new Set([...host.querySelectorAll(".alias")].map((a) => a.dataset.col));
    host._linked = aliases;
    $("#meta").textContent = m.kind + " · " + m.output_columns.length + " output columns (" + aliases.size + " linked in the text) · " + rows.length + " row conditions · " +
      [...host.querySelectorAll(".ref")].length + " ref() calls";
    markOn();
  }

  function markOn() {
    document.querySelectorAll(".alias.on, .mk.on").forEach((n) => n.classList.remove("on"));
    document.querySelectorAll(".row.cond-on").forEach((n) => n.classList.remove("cond-on"));
    if (curCol) document.querySelectorAll('.alias[data-col="' + CSS.escape(curCol) + '"]').forEach((n) => n.classList.add("on"));
    if (curFilter != null) {
      document.querySelectorAll('.mk[data-f="' + curFilter + '"]').forEach((n) => n.classList.add("on"));
      const cl = $("#lines")._condLines || [];
      cl.forEach((fs, l) => { if (fs.includes(curFilter)) { const r = document.querySelector('.row[data-l="' + l + '"]'); if (r) r.classList.add("cond-on"); } });
    }
  }

  /* ---------- inspector ---------- */
  const insp = $("#insp");
  const put = (...xs) => insp.append(...xs.flat().filter((x) => x != null && x !== false && x !== ""));
  const tchip = (t) => el("span", { class: "tchip", style: "background:" + Kumo.transformColor(t) }, t);
  const lnk = (label, fn) => el("button", { class: "lnk", type: "button", onclick: fn }, label);
  function colLink(table, column) {
    if (P.models[table]) return lnk(Kumo.short(table) + "." + column, () => open(table, column, true));
    return el("span", { class: "mono small" }, Kumo.short(table) + "." + column);
  }
  function filterItem(f) {
    return el("li", null, el("span", { class: "mk " + (f.effect === "matches_only" ? "outer" : f.effect === "feeds_value" ? "value" : ""), "aria-hidden": "true" }, KIND_LETTER[f.kind] || "?"),
      el("span", null, el("code", null, f.condition), el("span", { class: "faint small" }, " · " + f.effect.replace(/_/g, " ") + (f.scope && f.scope !== "main" ? " · " + f.scope : ""))));
  }
  function tableList(keys) {
    return el("ul", null, keys.map((u) => el("li", null, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(u) }),
      P.models[u] ? lnk(Kumo.short(u), () => open(u, null, true)) : el("span", { class: "mono small" }, Kumo.short(u)),
      P.sources[u] ? el("span", { class: "faint small" }, "source") : null)));
  }
  function backBtn() {
    return history.length ? el("p", { class: "back" }, lnk("← back to " + Kumo.table(history[history.length - 1]), () => { const k = history.pop(); open(k, null, false); })) : null;
  }
  function renderInspector() {
    insp.textContent = "";
    const m = P.models[cur];
    if (curFilter != null) {
      const f = located[curFilter].row;
      put(backBtn() || "", el("p", { class: "label" }, f.kind + " condition"), el("div", { class: "pre", style: "margin-top:6px" }, f.condition),
        el("h3", null, "Effect"), el("p", { class: "small" }, el("b", null, f.effect.replace(/_/g, " ")), ". " + (EFFECT[f.effect] || "")),
        el("dl", { class: "kv" },
          el("dt", null, "scope"), el("dd", null, f.scope || "main"),
          el("dt", null, "touches"), el("dd", null, String(f.touches || "").replace(/_/g, " ")),
          el("dt", null, "incremental only"), el("dd", null, f.incremental_only ? "yes" : "no"),
          el("dt", null, "columns complete"), el("dd", null, f.columns_complete ? "yes" : "no")),
        el("h3", null, "Columns it reads"),
        el("ul", null, (f.columns || []).map((c) => el("li", null, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(c.table) }), colLink(c.table, c.column)))),
        el("p", { style: "margin-top:12px" }, lnk("Show model overview", () => { curFilter = null; markOn(); renderInspector(); })));
      return;
    }
    if (curCol) {
      const lin = explain[cur + "." + curCol];
      const doc = (m.columns_doc || {})[curCol];
      put(backBtn() || "",
        el("p", { class: "label" }, "Output column of " + Kumo.short(cur)),
        el("h2", { style: "margin:4px 0 8px" }, curCol),
        lin ? el("div", { style: "display:flex;gap:8px;align-items:center;flex-wrap:wrap" }, tchip(lin.transform), el("span", { class: "faint small" }, "status: " + lin.status + (lin.reason ? " (" + lin.reason.replace(/_/g, " ") + ")" : ""))) : null,
        doc && doc.description ? el("p", { class: "doc" }, doc.description) : null);
      if (lin) {
        if (lin.expression) put(el("h3", null, "Expression"), el("div", { class: "pre" }, lin.expression));
        put(el("h3", null, "Sources (" + lin.sources.length + ")"),
          lin.sources.length ? el("ul", null, lin.sources.map((s) => el("li", null, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(s.table) }), colLink(s.table, s.column),
            Kumo.isSource(s.table) ? el("span", { class: "faint small" }, "source") : null))) : el("p", { class: "small faint" }, lin.status === "constant" ? "A constant: no upstream column." : "None resolved."));
        if (lin.aggregation_keys && lin.aggregation_keys.length) put(el("h3", null, "Aggregated by"), el("div", { class: "cols" }, lin.aggregation_keys.map((c) => el("button", { type: "button", onclick: () => open(cur, c, false) }, c))));
        if (lin.partition_keys && lin.partition_keys.length) put(el("h3", null, "Partitioned by"), el("div", { class: "cols" }, lin.partition_keys.map((c) => el("button", { type: "button", onclick: () => open(cur, c, false) }, c))));
        put(el("h3", null, "Row conditions that reach it (" + (lin.filters || []).length + ")"),
          (lin.filters || []).length ? el("ul", null, lin.filters.map(filterItem)) : el("p", { class: "small faint" }, "None."));
        if ((lin.steps || []).length) put(el("h3", null, "Steps"), el("ul", null, lin.steps.map((s) => el("li", null, el("span", { class: "faint small" }, s.scope), el("code", null, s.expression || s.reference || "")))));
      }
      if (!$("#lines")._linked.has(curCol)) put(el("p", { class: "small faint", style: "margin-top:10px" }, "This column is not named in the select lists of the SQL text (for example it comes from SELECT *)."));
      put(el("p", { style: "margin-top:14px" }, lnk("Show model overview", () => { curCol = null; markOn(); renderInspector(); })));
      return;
    }
    // overview
    const unloc = located.filter((f) => f.start < 0);
    const linked = $("#lines")._linked;
    put(backBtn() || "",
      el("p", { class: "label" }, m.kind + " · " + Kumo.dataset(cur)),
      el("h2", { style: "margin:4px 0 6px" }, Kumo.table(cur)),
      m.description ? el("p", { class: "doc" }, m.description) : null,
      el("dl", { class: "kv" },
        el("dt", null, "reads"), el("dd", null, tableList(P.upstream[cur] || [])),
        el("dt", null, "read by"), el("dd", null, (P.downstream[cur] || []).length ? tableList(P.downstream[cur]) : "nothing in the project")),
      el("h3", null, "Output columns"),
      el("div", { class: "cols" }, m.output_columns.map((c) => {
        const lin = explain[cur + "." + c];
        return el("button", { type: "button", class: linked.has(c) ? "" : "unlinked", onclick: () => open(cur, c, false), title: lin ? lin.transform : "" },
          el("i", { style: "background:" + Kumo.transformColor(lin ? lin.transform : "unknown") }), c);
      })),
      el("h3", null, "Row conditions (" + located.length + ")"),
      located.length ? el("ul", null, located.map((f, i) => {
        const li = filterItem(f.row);
        li.style.cursor = "pointer";
        li.addEventListener("click", () => { curFilter = i; markOn(); renderInspector(); });
        return li;
      })) : el("p", { class: "small faint" }, "None: every input row reaches the output."),
      unloc.length ? el("p", { class: "small faint", style: "margin-top:8px" }, unloc.length + " condition(s) could not be placed in the text.") : null,
      el("p", { class: "small faint", style: "margin-top:12px" }, "Click an underlined column, a ref() or a gutter mark."));
  }

  /* ---------- events ---------- */
  const lines = $("#lines");
  function activate(t) {
    const a = t.closest(".alias"), r = t.closest(".ref"), mk = t.closest(".mk");
    if (t.closest(".star")) { curCol = null; curFilter = null; markOn(); renderInspector(); return; }
    if (a) { curCol = a.dataset.col; curFilter = null; markOn(); renderInspector(); try { window.history.replaceState(null, "", "#" + encodeURIComponent(Kumo.short(cur) + "." + curCol)); } catch (e) { /* */ } }
    else if (r && r.dataset.ref) {
      const k = r.dataset.ref;
      if (P.models[k]) open(k, null, true);
      else { curCol = null; curFilter = null; markOn(); showSource(k); }
    } else if (mk) { curFilter = +mk.dataset.f; curCol = null; markOn(); renderInspector(); }
  }
  function showSource(k) {
    const s = P.sources[k];
    insp.textContent = "";
    put(el("p", { class: "label" }, "declared source"), el("h2", { style: "margin:4px 0 8px" }, Kumo.short(k)),
      el("p", { class: "doc" }, "The project reads this table but does not build it. Read by " + (P.downstream[k] || []).length + " model(s)."),
      el("h3", null, "Declared columns (" + (s.columns || []).length + ")"),
      el("div", { class: "cols" }, (s.columns || []).map((c) => el("span", { class: "chip mono" }, c))),
      el("h3", null, "Read by"),
      el("ul", null, (P.downstream[k] || []).map((u) => el("li", null, el("span", { class: "dot", style: "background:" + Kumo.datasetColor(u) }), lnk(Kumo.short(u), () => open(u, null, true))))),
      el("p", { style: "margin-top:14px" }, lnk("Back to " + Kumo.table(cur), () => renderInspector())));
  }
  lines.addEventListener("click", (e) => activate(e.target));
  lines.addEventListener("keydown", (e) => { if ((e.key === "Enter" || e.key === " ") && e.target.matches(".alias,.ref,.mk,.star")) { e.preventDefault(); activate(e.target); } });
  lines.addEventListener("mouseover", (e) => {
    const a = e.target.closest(".alias"), r = e.target.closest(".ref"), mk = e.target.closest(".mk"), st = e.target.closest(".star");
    let html = null;
    if (st) {
      const linked = $("#lines")._linked;
      const rest = P.models[cur].output_columns.filter((c) => !linked.has(c));
      html = "<b>SELECT *</b> passes the input's columns through" + (rest.length ? ":<br>" + rest.map((c) => '<span class="mono small">' + esc(c) + "</span>").join(", ") : ".") + '<br><span class="faint small">Click for the model overview</span>';
    }
    if (a) {
      const lin = explain[cur + "." + a.dataset.col];
      if (lin) html = "<b>" + esc(a.dataset.col) + "</b> · " + esc(lin.transform) + (lin.expression ? '<br><span class="mono small">' + esc(String(lin.expression).slice(0, 120)) + "</span>" : "") +
        "<br>" + (lin.sources.length ? lin.sources.slice(0, 4).map((s) => '<span class="small">← ' + esc(Kumo.short(s.table) + "." + s.column) + "</span>").join("<br>") + (lin.sources.length > 4 ? '<br><span class="faint small">+' + (lin.sources.length - 4) + " more</span>" : "") : '<span class="faint small">no upstream column</span>');
    } else if (r) {
      const k = r.dataset.ref;
      if (k && P.models[k]) html = "<b>" + esc(Kumo.short(k)) + "</b> · " + esc(P.models[k].kind) + " · " + P.models[k].output_columns.length + " columns" + (P.models[k].description ? '<br><span class="muted small">' + esc(P.models[k].description.slice(0, 140)) + "</span>" : "") + '<br><span class="faint small">Click to open</span>';
      else if (k) html = "<b>" + esc(Kumo.short(k)) + "</b> · declared source · " + (P.sources[k].columns || []).length + " columns";
      else html = "Not resolved to a project table";
    } else if (mk) {
      const f = located[+mk.dataset.f].row;
      html = "<b>" + esc(f.kind) + "</b> · " + esc(f.effect.replace(/_/g, " ")) + '<br><span class="mono small">' + esc(f.condition.slice(0, 140)) + "</span><br><span class=\"small muted\">" + esc(EFFECT[f.effect] || "") + "</span>";
    }
    if (html) { tip.innerHTML = html; tip.hidden = false; place(e.clientX, e.clientY); }
  });
  lines.addEventListener("mousemove", (e) => { if (!tip.hidden) place(e.clientX, e.clientY); });
  lines.addEventListener("mouseout", (e) => { if (!e.relatedTarget || !e.relatedTarget.closest || !e.relatedTarget.closest(".alias,.ref,.mk,.star")) tip.hidden = true; });
  sel.addEventListener("change", () => open(sel.value, null, true));
  const step = (d) => { const i = modelKeys.indexOf(cur); open(modelKeys[(i + d + modelKeys.length) % modelKeys.length], null, false); };
  $("#prev").addEventListener("click", () => step(-1));
  $("#next").addEventListener("click", () => step(1));

  /* ---------- start ---------- */
  let start = "monorail-sample.finance_reporting_company_dev.department_cost_monthly", startCol = "total_actual_cost_usd";
  try {
    const h = decodeURIComponent(location.hash.slice(1));
    if (h) {
      const k = modelKeys.find((m) => h === Kumo.short(m) || h.startsWith(Kumo.short(m) + "."));
      if (k) { start = k; startCol = h.length > Kumo.short(k).length ? h.slice(Kumo.short(k).length + 1) : null; if (startCol && !P.models[k].output_columns.includes(startCol)) startCol = null; }
    }
  } catch (e) { /* ignore */ }
  open(start, startCol, false);
})();
