import { bindings, defineConfig, exports } from "cf/config";
import * as entrypoint from "./build/worker/shim.mjs" with { type: "cf-worker" };

export default defineConfig({
  worker: {
    name: "bili-syncplay-worker",
    entrypoint,
    compatibilityDate: "2026-12-20",
    domains: ["bili-sync.muyanxin.cn"],
    exports: {
      Gateway: exports.durableObject({ storage: "sqlite" }),
      RoomObject: exports.durableObject({ storage: "sqlite" }),
    },
    env: {
      GATEWAYS: bindings.durableObject({ worker: "bili-syncplay-worker", exportName: "Gateway" }),
      ROOMS: bindings.durableObject({ worker: "bili-syncplay-worker", exportName: "RoomObject" }),
      ALLOWED_ORIGINS: bindings.text(
        [
          "https://bilisail.invalid",
          "https://bilipai.invalid",
          "chrome-extension://lbmckljnginagfabglpfdepofoglfdkj",
          "chrome-extension://cpgcalajpoihfgfeidmnijcdimnjniam",
        ].join(","),
      ),
    },
  },
});
