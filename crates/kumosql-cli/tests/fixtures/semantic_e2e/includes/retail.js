// Shared constants and guards for the retail models.
const LARGE_ORDER_AMOUNT = Number("250");
const CURRENCY = String("USD");

function positive(value, label) {
  const n = Number(value);
  if (!(n > 0)) {
    throw new Error(label + " must be positive");
  }
  return n;
}

function channelLabel(code) {
  if (code === "web") {
    return "Online";
  }
  if (code === "pos") {
    return "In store";
  }
  throw new Error("unknown sales channel");
}

module.exports = { LARGE_ORDER_AMOUNT, CURRENCY, positive, channelLabel };
