// Check the plan bytes against a retained 64-root Stage 0 control before Stage 1.
import { readFileSync } from "node:fs";
import { isDeepStrictEqual } from "node:util";
import { readPlanFiles } from "../src/n3.mjs";

function verify(planDir, referencePath) {
  const reference = JSON.parse(readFileSync(referencePath, "utf8"));
  if (reference.schema !== "eko.n3-stage0/1" || reference.producer !== "cargo-vip-stage0-build" ||
      reference.exit_code !== 0) {
    throw new Error("expected a successful N3 Stage 0 control receipt");
  }
  if (!Array.isArray(reference.rows) || reference.rows.length !== 64) {
    throw new Error("expected 64 measured root rows in the control receipt");
  }
  const plans = readPlanFiles(planDir);
  if (plans.length !== reference.rows.length) {
    throw new Error("expected 64 planned roots, found " + plans.length);
  }

  const remaining = new Map(plans.map(plan => [plan.root.key, plan]));
  for (const row of reference.rows) {
    const plan = remaining.get(row.root);
    if (!plan) throw new Error("missing or repeated control root " + row.root);
    if (row.exit_code !== 0 || row.scope !== "cold-closure" || row.dependencies_prepared !== false ||
        !Number.isFinite(row.wall_ms) || row.wall_ms <= 0) {
      throw new Error("expected a successful cold measurement for " + row.root);
    }
    if (plan.hash !== row.graph_sha256) {
      throw new Error("graph SHA-256 differs from the control for " + row.root);
    }
    if (plan.root.crate_root !== row.crate_root || !isDeepStrictEqual(plan.root.identity, row.identity)) {
      throw new Error("graph root identity differs from the control for " + row.root);
    }
    remaining.delete(row.root);
  }
}

try {
  const [planDir, flag, referencePath, ...extra] = process.argv.slice(2);
  if (!planDir || flag !== "--n3-reference" || !referencePath || extra.length) {
    throw new Error("usage: bun scripts/verify-n3-plan.mjs PLAN_DIR --n3-reference REFERENCE_JSON");
  }
  verify(planDir, referencePath);
  console.log("Verified all 64 graph hashes and root identities against the N3 control.");
} catch (error) {
  console.error("N3 plan verification: " + error.message);
  process.exitCode = 2;
}
