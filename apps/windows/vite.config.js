import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";

const host = process.env.TAURI_DEV_HOST;
const tauriDebug = Boolean(process.env.TAURI_ENV_DEBUG) && process.env.TAURI_ENV_DEBUG !== "false";

export default defineConfig({
  plugins: [svelte()],
  publicDir: "../../packages/desktop-ui/public",
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    fs: {
      allow: ["..", "../..", "../../packages/desktop-ui"],
    },
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  envPrefix: ["VITE_", "TAURI_ENV_"],
  build: {
    target: "chrome105",
    minify: tauriDebug ? false : "esbuild",
    sourcemap: tauriDebug,
  },
});
