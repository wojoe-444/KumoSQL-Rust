// Helpers with escaped quotes, a regular expression, Number(...) and throw guards.
const QUOTE = "say \"hi\"";
const APOSTROPHE = 'region\'s';
const LIMIT = Number("10");
const DAYS = Number(7);

function quoted(name) {
  if (!name) {
    throw new Error("name is required");
  }
  return `"${name}"`;
}

function escapeQuotes(value) {
  return value.replace(/"/g, "\\\"");
}

function regionLabel(code) {
  return code === "na" ? "North \"America\"" : 'Other\'s';
}

const limitSql = () => `LIMIT ${LIMIT}`;

module.exports = { QUOTE, APOSTROPHE, LIMIT, DAYS, quoted, escapeQuotes, regionLabel, limitSql };
