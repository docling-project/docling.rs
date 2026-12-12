// The web app builds into ONE file — dist/index.html with every script and
// style inlined — which the server embeds (include_str!) and serves at `/`:
// no Node at run time, no asset routes, nothing loaded from elsewhere.
// `npm run dev` proxies the API to a running server (RAG_DEV_API, default
// http://127.0.0.1:8080).
import { defineConfig } from "vite";
import { viteSingleFile } from "vite-plugin-singlefile";

const api = process.env.RAG_DEV_API ?? "http://127.0.0.1:8080";

export default defineConfig({
  plugins: [viteSingleFile()],
  esbuild: { jsx: "automatic", jsxImportSource: "preact" },
  build: { target: "es2022", outDir: "dist", emptyOutDir: true, reportCompressedSize: false },
  server: {
    proxy: {
      "/api": { target: api, ws: true },
      "/health": api,
      "/oauth": api,
    },
  },
});
