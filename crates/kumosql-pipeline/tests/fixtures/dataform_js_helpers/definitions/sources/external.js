// External sources: benign extra properties such as primaryKey are ignored by Dataform 3.x
declare({
  database: "raw-project",
  schema: "raw",
  name: "orders",
  primaryKey: ["order_id"],
  description: "Raw orders",
});
declare({ schema: "raw", name: "customers", primaryKey: "customer_id", owner: "data-team" });
