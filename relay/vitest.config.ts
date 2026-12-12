import { cloudflareTest } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";
import { TEST_APPROVAL_CODE, TEST_RELAY_SECRET, TEST_RPC_TIMEOUT_MS } from "./test/constants.ts";

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: { configPath: "./wrangler.jsonc" },
      miniflare: {
        bindings: {
          RELAY_SECRET: TEST_RELAY_SECRET,
          APPROVAL_CODE: TEST_APPROVAL_CODE,
          // A short PC answer timeout, so the timeout test does not wait the real 15 s.
          RPC_TIMEOUT_MS: String(TEST_RPC_TIMEOUT_MS),
        },
      },
    }),
  ],
  test: {
    include: ["test/**/*.test.ts"],
    // One Durable Object instance serves the whole relay, so test files run one at a time.
    fileParallelism: false,
    maxWorkers: 1,
    testTimeout: 30_000,
  },
});
