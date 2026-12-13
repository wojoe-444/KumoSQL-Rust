import { Kumo } from "@kumosql/core";
const engine = await Kumo.init();
console.log(engine.analyze("select id from orders"));
