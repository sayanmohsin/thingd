# Bun 1.5 with the native Thingd SDK

Bun 1.5 apps can use the full `@thingd/sdk` and run Thingd's Rust engine in
process through the existing `@thingd/native` Node-API addon. Install the same
public SDK package used by Node.js apps:

```bash
bun add @thingd/sdk
```

Open the native driver with the same SDK call:

```ts
import { ThingD } from "@thingd/sdk";

const db = await ThingD.open({
  driver: "native",
  path: "./data/thingd",
});

await db.put("notes", { id: "bun", text: "Bun runs the Rust engine in process." });
console.log(await db.get("notes", "bun"));
await db.close();
```

The `@thingd/native` package is an optional dependency of `@thingd/sdk` and
contains prebuilt addons for the supported operating systems and architectures.
The addon uses Node-API; install a supported native prebuild for the Bun
platform you deploy.

## Verify Bun and AOT

The repository includes a runnable example with Bun-specific checks. From the
repository root, first build the native addon, then run the example checks:

```bash
pnpm --filter @thingd/native build
cd examples/bun-native
bun check --no-script -p tsconfig.json
bun test
bun run src/index.ts
```

To build and run the example as a host-platform AOT executable:

```bash
bun compile --aot --aot-allow-code-from-disk \
  --asset ../../packages/thingd-native/dist/thingd_native.node \
  src/index.ts --outfile dist/thingd-bun-native
./dist/thingd-bun-native
```

The executable writes and reads an object through the native addon. AOT
compilation is platform-specific; compile on the same platform and architecture
as the Thingd native prebuild you intend to load. `--asset` embeds the `.node`
prebuild into the executable; the example is tested with the source addon file
removed after compilation to verify the embedded copy loads. The compiled
example is verified in the Thingd CI workflow.

## HTTP sidecar option

Use [`@thingd/sdk/client`](/bun-hono) when the Rust sidecar should run as a
separate process, or when the app targets a runtime without a supported native
Thingd addon.
