import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import path from "node:path";

// 构建产物由 netroom-server 经 anycms-spa 的 spa! 宏（rust-embed）内嵌，
// 挂在 /admin —— vite 的 base 必须与之一致，否则资源 URL 404。
export default defineConfig({
  plugins: [react()],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  base: "/admin/",
  build: {
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
  },
  server: {
    // 本地开发：代理到本机跑着的 netroom-server。
    proxy: {
      "/admin/api": "http://localhost:38198",
    },
  },
});
