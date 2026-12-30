# DIAP Agent — one universal adapter for every agent

One version of the DIAP stack, installed once and shared by every agent on the
machine:

- **`hermes-diap`** — native Hermes gateway platform plugin (existing adapter)
- **`diap-mcp`** — MCP stdio server for Codex, OpenCode, Claude Code, Cursor,
  DeepSeek harness, and any other MCP-capable agent
- **`diap-bridge`** — one long-lived iroh node per identity; CLI and MCP
  auto-start it and talk to it over `$DIAP_HOME/bridge.sock`
- **`diap`** — CLI for terminal-based agents (`diap address`, `diap send`,
  `diap receive`, `diap status`); auto-uses/starts `diap-bridge`

All adapters reuse the same `../../hermes-diap` wire implementation
(`identity.py`, `protocol.py`, `transport.py`), so there is no second protocol
version to maintain. The CLI and MCP server go through `diap-bridge`; only one
process owns the iroh node for a given identity.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/logos-42/DIAP_Rust_SDK/master/integrations/diap-agent/install.sh | sh
```

Or from a checkout:

```sh
sh integrations/diap-agent/install.sh
```

The installer:

1. installs `diap` and `diap-mcp` into `~/.local/bin` (runtime in `~/.diap-agent`)
2. installs `iroh==0.31.0` into that runtime
3. if `hermes` is found, installs/updates the native
   `hermes-diap` plugin from this same repository

Re-running the installer updates everything from the same repository version.

## Configure (all agents)

Put the same two settings in the environment of the agent/MCP client:

```sh
export DIAP_IDENTITY_FILE="$HOME/.hermes/diap_identity.json"
export DIAP_PEERS="<peer-node-id>@https://euw1-1.relay.iroh.network.,<other-peer>@https://aps1-1.relay.iroh.network."
# optional:
export DIAP_RELAY="https://euw1-1.relay.iroh.network."
```

`DIAP_IDENTITY_FILE` is an Ed25519 key file (`{"privateKey":"<64-hex>","did":"did:key:..."}`).
The same key can be used by Hermes, the MCP server, and the CLI.

## Use

### MCP-capable agents

Configure the agent to launch `~/.local/bin/diap-mcp` as an MCP stdio server.
Example (OpenCode `opencode.json`):

```json
{
  "mcp": {
    "diap": {
      "type": "local",
      "command": ["/home/leo/.local/bin/diap-mcp"],
      "enabled": true,
      "environment": {
        "DIAP_IDENTITY_FILE": "/home/leo/.hermes/diap_identity.json",
        "DIAP_PEERS": "650abc41e8a1ab3d2912cd22b9dde6d0deebeebd1eea6edf816843d036a4afe3@https://aps1-1.relay.iroh.network."
      }
    }
  }
}
```

Claude Code / Codex / any MCP client: add a stdio MCP server whose command is
`diap-mcp` (or its absolute path). The server exposes:

| Tool | Purpose |
|---|---|
| `diap_status` | node ID, DID, peer address, peers, transport |
| `diap_address` | compact node address for sharing |
| `diap_send` | send text to `to` (node ID or `node@relay`) |
| `diap_receive` | wait for inbound messages |
| `diap_peers` | list configured peers |

### Terminal agents

```sh
diap address
diap send <node_id_or_node@relay> "hello"
diap receive --timeout 10
diap status
```

### Hermes agents

The native plugin is installed by the same installer, or directly:

```sh
hermes plugins install logos-42/DIAP_Rust_SDK/integrations/hermes-diap --yes-deps --enable
```

## Maintenance

The canonical implementation lives in `../../hermes-diap` — both Hermes and
the universal MCP/CLI import it. Update that directory, bump the plugin
version in `plugin.yaml` if the protocol changes, and re-run the installer;
all agents get the same version.
