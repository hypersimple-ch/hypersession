import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

function resolveProxyHost(host: string | undefined): string {
  const trimmed = host?.trim();
  if (!trimmed || trimmed === "0.0.0.0") return "127.0.0.1";
  if (trimmed === "::" || trimmed === "[::]") return "[::1]";
  const bare = trimmed.replace(/^\[|\]$/g, "");
  return bare.includes(":") ? `[${bare}]` : bare;
}

function parsePort(raw: string | undefined, fallback: number): number {
  const parsed = Number(raw);
  return Number.isInteger(parsed) && parsed >= 1 && parsed <= 65535 ? parsed : fallback;
}

const serverHost = resolveProxyHost(process.env.HOST);
const serverPort = parsePort(process.env.PORT, 4310);
const webHost = process.env.WEB_HOST?.trim() || "127.0.0.1";
const webPort = parsePort(process.env.WEB_PORT, 5173);

export default defineConfig({
  plugins: [react()],
  server: {
    host: webHost,
    port: webPort,
    strictPort: true,
    proxy: {
      "/api": `http://${serverHost}:${serverPort}`,
      "/ws": {
        target: `ws://${serverHost}:${serverPort}`,
        ws: true,
      },
    },
  },
});
