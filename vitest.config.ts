import { defineConfig } from "vitest/config";

// Unit tests cover plain TS helpers only, so no SvelteKit plugin here.
export default defineConfig({
  test: {
    include: ["src/**/*.test.ts"],
    environment: "node",
  },
});
