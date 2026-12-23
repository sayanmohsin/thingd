import { ThingD } from "@thingd/sdk";

const path = process.env.THINGD_EXAMPLE_DATA_PATH ?? "./data/thingd-bun";
const db = await ThingD.open({ driver: "native", path });

try {
  const id = "bun-native-example";
  await db.put("runtime-checks", { id, runtime: "Bun", engine: "Thingd Rust native addon" });
  const stored = await db.get("runtime-checks", id);

  if (stored?.runtime !== "Bun" || stored.engine !== "Thingd Rust native addon") {
    throw new Error("Thingd native read after write returned unexpected data");
  }

  console.log(JSON.stringify({ ok: true, path, stored }));
} finally {
  await db.close();
}
