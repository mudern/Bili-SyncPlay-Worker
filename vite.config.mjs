import { cloudflare } from "@cloudflare/vite-plugin";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [cloudflare()],
  // Bind to IPv4 loopback so 127.0.0.1 (including `adb reverse`) reaches the
  // dev Worker; Vite's default `localhost` can resolve to IPv6 only.
  server: { host: "127.0.0.1", port: 5173 },
});
