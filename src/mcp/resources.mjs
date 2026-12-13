export function buildResourceList() {
  return [
    {
      uri: "bridge://status",
      name: "Bridge Status",
      description: "Live status of Agent Connect backends, configuration, and running subagents.",
      mimeType: "application/json",
    },
    {
      uri: "bridge://agents",
      name: "Agents Roster",
      description: "List of recent and active multi-agent subagent instances.",
      mimeType: "application/json",
    },
  ];
}

export function buildResourceTemplates() {
  return [
    {
      uriTemplate: "bridge://agents/{agent_id}",
      name: "Agent Detail",
      description: "Detailed record, turn history, and events for a specific agent_id.",
      mimeType: "application/json",
    },
  ];
}

export function createResourceReader({ registry, store, config }) {
  return async function readResource(uri) {
    if (uri === "bridge://status") {
      const backends = await registry.listBackends(config);
      return {
        contents: [
          {
            uri,
            mimeType: "application/json",
            text: JSON.stringify(
              {
                server: "agent-connect",
                version: "0.1.0",
                running_agents: store.runningCount,
                queued_agents: store.queuedCount,
                awaiting_input_agents: store.awaitingInputCount,
                stored_agents: store.totalCount,
                default_permission_mode: config.defaultPermissionMode,
                default_transport: config.defaultTransport,
                live_session_idle_ms: config.liveSessionIdleMs,
                default_timeout_ms: config.defaultTimeoutMs,
                default_wait_timeout_ms: config.defaultWaitTimeoutMs,
                max_concurrency: config.maxConcurrency,
                backends,
              },
              null,
              2
            ),
          },
        ],
      };
    }

    if (uri === "bridge://agents") {
      const items = store.list({ limit: 50 }).map((r) =>
        store.summarize(r, { compact: true })
      );
      return {
        contents: [
          {
            uri,
            mimeType: "application/json",
            text: JSON.stringify({ agents: items }, null, 2),
          },
        ],
      };
    }

    const prefix = "bridge://agents/";
    if (uri.startsWith(prefix)) {
      const agentId = decodeURIComponent(uri.slice(prefix.length));
      const rec = store.get(agentId);
      if (!rec) {
        throw new Error(`Resource not found: ${uri}`);
      }
      const detail = store.summarize(rec, {
        maxOutputChars: config.maxResponseChars,
        includeEvents: true,
        includeTurns: true,
      });
      return {
        contents: [
          {
            uri,
            mimeType: "application/json",
            text: JSON.stringify(detail, null, 2),
          },
        ],
      };
    }

    throw new Error(`Unknown resource URI: ${uri}`);
  };
}
