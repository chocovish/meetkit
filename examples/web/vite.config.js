import { createToken } from "@meetkit/server";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

const credentials = {
  apiKey: process.env.MEETKIT_API_KEY ?? "devkey",
  apiSecret: process.env.MEETKIT_API_SECRET ?? "secret",
};

/**
 * Stands in for your backend. It gives anyone any role they ask for, so it is for trying things
 * out only. A real one checks who is asking first.
 */
const tokens = {
  name: "meetkit-dev-tokens",
  configureServer(server) {
    server.middlewares.use("/api/token", async (req, res) => {
      const q = new URL(req.url, "http://localhost").searchParams;
      const name = q.get("name") || "Guest";
      const token = await createToken(credentials, {
        identity: q.get("identity") || `${name}-${crypto.randomUUID().slice(0, 6)}`,
        name,
        room: q.get("room") || "demo",
        grants: { role: q.get("role") || undefined, roomRecord: q.get("role") === "host" },
      });
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify({ token }));
    });
  },
};

export default defineConfig({
  plugins: [react(), tokens],
  build: { rollupOptions: { input: ["index.html", "webinar.html"] } },
});
