// Point-of-sale tables loaded by the ingestion job. primaryKey is team metadata that
// Dataform itself ignores on declare().
declare({
  database: "acme-retail",
  schema: "pos",
  name: "orders",
  primaryKey: ["order_id"],
  description: "One row per order captured at a till or on the web shop.",
});
declare({
  database: "acme-retail",
  schema: "pos",
  name: "order_lines",
  primaryKey: ["order_id", "line_number"],
  description: "One row per product line of an order.",
});
