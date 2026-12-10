// Generates src/schema.ts from openapi.json. `--check` fails instead of writing
// when the committed file differs, so CI catches a stale client.
//
// openapi.json itself is written by the Rust side: `just openapi`.

import { readFile, writeFile } from "node:fs/promises";
import openapiTS, { astToString } from "openapi-typescript";

const HEADER = `// Generated from openapi.json by scripts/generate.ts. Do not edit.
// Regenerate with \`just openapi\` (or \`npm run generate\` here).

`;

const root = new URL("../", import.meta.url);
const source = new URL("openapi.json", root);
const target = new URL("src/schema.ts", root);

const ast = await openapiTS(source, {
  // Readonly types: a caller cannot mutate a response and pass it back as a request.
  immutable: true,
  // Emit `ErrorCode` etc. as runtime arrays too, so tests can iterate every code.
  enumValues: true,
  silent: true,
});
const generated = HEADER + astToString(ast);

if (process.argv.includes("--check")) {
  const committed = await readFile(target, "utf8").catch(() => "");
  if (committed !== generated) {
    console.error("src/schema.ts is out of date with openapi.json. Run `npm run generate`.");
    process.exit(1);
  }
  console.log("src/schema.ts is current.");
} else {
  await writeFile(target, generated);
  console.log("wrote src/schema.ts");
}
