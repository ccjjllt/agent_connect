import { defaultRegistry } from "./backends/registry.mjs";
import { loadConfig } from "./config.mjs";
import { createOrchestrator } from "./core/orchestrator.mjs";
import { createRunner } from "./core/runner.mjs";
import { createAgentStore } from "./core/store.mjs";
import { createMcpServer } from "./mcp/server.mjs";

export function createBridgeContext({
  cwd = process.cwd(),
  registry = defaultRegistry,
  storePath,
} = {}) {
  const config = loadConfig(cwd);
  const store = createAgentStore({
    storePath,
    maxStoredAgents: config.maxStoredAgents,
    maxEventBuffer: config.maxEventBuffer,
  });
  const runner = createRunner({ registry, store, config });
  const orchestrator = createOrchestrator({ runner, store, config });

  return {
    config,
    registry,
    store,
    runner,
    orchestrator,
    startMcpServer(ioOpts = {}) {
      const server = createMcpServer({
        registry,
        store,
        runner,
        orchestrator,
        config,
        ...ioOpts,
      });
      return server.start();
    },
  };
}
