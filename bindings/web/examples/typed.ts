import { Kumo } from "@kumosql/core";

const engine = await Kumo.init();
const result = engine.analyze("select 1");
if (result.status === "error") {
  console.log(result.code);
} else {
  const joins: number = result.report.complexity.metrics.joins;
  console.log(joins);
}
