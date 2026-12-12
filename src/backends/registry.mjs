import { codexBackend } from "./codex.mjs";
import { grokBackend } from "./grok.mjs";
import { opencodeBackend } from "./opencode.mjs";

const ALIASES = {
  codex: "codex",
  "codex-cli": "codex",
  opencode: "opencode",
  "open-code": "opencode",
  oc: "opencode",
  grok: "grok",
  "grok-cli": "grok",
};

export function createRegistry(initialBackends = null) {
  const backends = new Map();
  const list = initialBackends || [codexBackend, opencodeBackend, grokBackend];
  for (const b of list) {
    backends.set(b.id, b);
  }

  return {
    register(backend) {
      backends.set(backend.id, backend);
    },

    normalizeId(name) {
      if (!name) return null;
      const key = String(name).trim().toLowerCase();
      if (backends.has(key)) return key;
      return ALIASES[key] || key;
    },

    getBackend(name) {
      const id = this.normalizeId(name);
      const backend = id ? backends.get(id) : null;
      if (!backend) {
        const available = Array.from(backends.keys()).join(", ");
        throw new Error(`Unknown backend '${name}'. Available backends: ${available}`);
      }
      return backend;
    },

    listIds() {
      return Array.from(backends.keys());
    },

    async listBackends(config) {
      const results = await Promise.all(
        Array.from(backends.values()).map((b) => b.detect(config))
      );
      return results;
    },

    async listModels(config, { backend = "all", ...opts } = {}) {
      const target = String(backend || "all").trim().toLowerCase();
      if (target === "all") {
        const entries = await Promise.all(
          Array.from(backends.values()).map((b) => b.listModels(config, opts))
        );
        return { backends: entries };
      }
      const adapter = this.getBackend(target);
      return adapter.listModels(config, opts);
    },
  };
}

export const defaultRegistry = createRegistry();
