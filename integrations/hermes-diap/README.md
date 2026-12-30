# Hermes DIAP Platform Plugin

A [Hermes Agent](https://github.com/NousResearch/hermes-agent) gateway **platform plugin**
(`kind: platform`) that connects Hermes to the DIAP (Decentralized Identity Agent Protocol)
peer-to-peer agent network. Inbound DIAP messages become Hermes turns; Hermes replies are
sent back to the peer as DIAP gossip messages.

It uses the Hermes Python Plugin SDK (`hermes_sdk.platform`) and is wire-compatible with the
DIAP Python SDK (`diap-sdk` / `diap.iroh_communicator`): the same topic derivation, JSON
envelope and payload records.

## How it works

```
DIAP peer (node_id)                          Hermes Gateway
      │  iroh gossip topic (32 bytes)              │
      ▼                                            ▼
  Envelope JSON  ──►  IrohGossipTransport  ──►  DiapPlatformAdapter  ──►  Hermes turn
  {"from","to",       (or DiapSdkTransport)      Inbound / Dispatch         │
   "payload",...}                                     ▲                     ▼
                                              Receipt ◄──  DiapPlatformAdapter.send(Outbound)
                                                  │
                                                  ▼
                                          Envelope JSON on gossip
```

### Topic

The default topic is the DIAP Python SDK default:

```
sha256(b"diap-agent-network-v1" + b"\x00" * 10)   # 32 bytes
```

`DIAP_TOPIC` (or `platforms.diap.extra.topic`) can be a 64-character hex string for a raw
32-byte topic, or any other string, which is SHA-256 hashed.

### Envelope

UTF-8 JSON, compatible with `diap.iroh_communicator.IrohMessage`:

```json
{"from": "<64-hex node id>", "to": "<64-hex node id>", "payload": "<hex bytes>", "ts": "2026-01-01T00:00:00.000000Z", "type": "hermes.message"}
```

### Hermes payload

Inside `payload` is a UTF-8 JSON document (`type`/`msg_type` is `hermes.message`):

```json
{
  "v": 1,
  "kind": "message",
  "text": "hello",
  "message_id": "hermes-…",
  "thread_id": null,
  "reply_to": null,
  "chat_id": null,
  "chat_type": "dm",
  "chat_name": "Peer B",
  "user_name": "Bob",
  "from_did": "did:key:z6Mk…"
}
```

- Targets are 64-character hex iroh **node IDs** (a `diap:` prefix is accepted on outbound
  `chat_id`s and normalised).
- If `chat_id` is omitted, the conversation is a DM addressed to the sender's node ID.
- If `chat_id` is present it must also be a node ID — use the node ID of the group or
  coordinator so Hermes can reply to it. Non-node `chat_id`s are ignored.
- `from_did` is optional and only informational (`user_id_alt` on inbound messages).
- Payload bytes that are not JSON are accepted as plain text from the sender.
- Only text is supported (no media/edit/typing/reactions).

### Identity

`DIAP_IDENTITY_FILE` points at a DIAP `KeyManager` JSON file (for example
`~/.bolloon/identity.json`) containing an Ed25519 `privateKey` hex string and/or `did`.
With a `privateKey`:

- the `did:key` is derived locally with `cryptography` (no `diap-sdk` or PyNaCl needed) and
  attached to outbound messages as `from_did`;
- the same Ed25519 key is used as the iroh node secret key, so the node ID is the hex public
  key and stays stable across restarts (and equals the key behind the `did:key`).

Without an identity file (or with a DID-only file), the iroh node uses a fresh random key on
each process start, so the node ID changes when the gateway restarts.

## Requirements

- Hermes Agent `>= 1.1.0` with the Python Plugin SDK (`hermes_sdk.platform`).
- Python package `iroh==0.31.0` (declared in `plugin.yaml`; installed by Hermes when plugin
  dependencies are approved, or manually into the Hermes runtime).

Do **not** install the full `diap-sdk==0.1.5` into the Hermes environment just for this
plugin: it asks for `cryptography<49,>=41`, which conflicts with Hermes's `cryptography`.
The native `iroh` transport needs only the single `iroh==0.31.0` wheel and speaks the same
wire protocol. If you already maintain a separate environment that has `diap-sdk` installed,
`DIAP_TRANSPORT=diap` wraps `diap.iroh_communicator.IrohCommunicator` directly.

## Install

From GitHub, with Hermes's plugin installer:

```bash
hermes plugins install logos-42/DIAP_Rust_SDK/integrations/hermes-diap
```

Or copy this directory to `~/.hermes/plugins/hermes-diap` and enable it:

```yaml
# ~/.hermes/config.yaml
plugins:
  enabled: [hermes-diap]
```

When Hermes asks about dependencies, allow `iroh==0.31.0`; alternatively install it into the
Hermes runtime manually with `uv pip install iroh==0.31.0`.

## Configure

Everything can be set through `~/.hermes/.env` (or the dashboard's channel settings) or via
`config.yaml`.

### Environment variables

| Variable | Description |
| --- | --- |
| `DIAP_PEERS` | Comma-separated bootstrap peers: `node_id[@relay_url][#direct_addr1,direct_addr2]` |
| `DIAP_PEERS_FILE` | Optional file (default `$HERMES_HOME/diap_peers.txt`, one peer per line, `#` comments); re-read on keepalive so new peers join without gateway restart |
| `DIAP_KEEPALIVE_SECONDS` | Periodic gossip resubscribe/peer-file sync interval (default 60; 0 disables) |
| `DIAP_TRANSPORT` | `auto` (default, native iroh), `diap` (full `diap-sdk` when installed), `loopback` (in-memory, tests) |
| `DIAP_TOPIC` | Gossip topic: 64-char hex or string to hash (default: DIAP network topic) |
| `DIAP_IDENTITY_FILE` | Path to a DIAP identity JSON file (pins node ID and attaches `did:key`) |
| `DIAP_HOME_CHANNEL` | Peer node ID for proactive/cron delivery |
| `DIAP_HOME_CHANNEL_NAME` / `DIAP_HOME_CHANNEL_THREAD_ID` | Display name / thread ID for the home channel |
| `DIAP_ALLOWED_USERS` | Comma-separated peer node IDs allowed to talk to the agent |
| `DIAP_ALLOW_ALL_USERS` | `true` lets any peer through (development only) |
| `DIAP_GROUP_ALLOWED_CHATS` | Comma-separated group node IDs allowed to interact |
| `DIAP_DM_POLICY` / `DIAP_GROUP_POLICY` | `pairing` (default), `allowlist`, `open`, `disabled` |
| `DIAP_LOOPBACK_NETWORK` / `DIAP_NODE_ID` | Loopback test transport name / fixed node ID |

### config.yaml

```yaml
gateway:
  platforms:
    diap:
      enabled: true
      extra:
        peers:
          - "<peer node id>@https://euw1-1.relay.iroh.network./#<ip>:<port>"
        transport: auto
        topic: null
        identity_file: ~/.bolloon/identity.json
      home_channel: "<peer node id>"
```

`platforms.diap.extra` overrides values seeded from environment variables.

### Access policy

By default `DIAP_DM_POLICY`/`DIAP_GROUP_POLICY` is `pairing`, Hermes's normal pairing flow.
For a private agent network, list known peer node IDs in `DIAP_ALLOWED_USERS` (with
`DIAP_DM_POLICY=allowlist`) or set `DIAP_ALLOW_ALL_USERS=true` only for development.

### Finding peers

On connect the adapter logs its own address:

```
DIAP platform connected: node_id=<64-hex> transport=IrohGossipTransport peers=1 did=did:key:z6Mk…
DIAP node address: <node_id>@<relay_url>#<direct1>,<direct2>,…
```

Share this address with peers (they add it to `DIAP_PEERS`) and add their addresses to your
`DIAP_PEERS` as well. Both sides exchanging addresses speeds up gossip bootstrap; a single
reachable side is often enough for it to connect.

## Testing

The offline suite (protocol, identity, loopback adapter) has no third-party test runner
requirements beyond Hermes's Python environment:

```bash
cd integrations/hermes-diap
PYTHONPATH="$HOME/.hermes/hermes-agent:$PWD" python -m unittest discover -s tests
```

Run the real-iroh end-to-end test (two adapters over live gossip; needs `iroh==0.31.0` on
`PYTHONPATH`, outbound UDP and the public relay):

```bash
DIAP_RUN_IROH_TESTS=1 \
  PYTHONPATH="$HOME/.hermes/hermes-agent:$PWD:<dir with iroh==0.31.0>" \
  python -m unittest discover -s tests
```

Validate the plugin manifest/SDK declarations with Hermes:

```bash
hermes plugins validate integrations/hermes-diap --require-sdk
hermes plugins manifest integrations/hermes-diap --check
```

## Limitations

- Text only; media, editing, typing indicators, reactions, and cards are not implemented.
- The plugin implements the DIAP Python SDK's `iroh==0.31.0` gossip wire protocol. It is not
  wire-compatible with peers built on the Rust SDK's `iroh` 1.4 stack, which uses a different
  transport implementation.
- Groups are point-to-point broadcasts to a group/coordinator node ID; there is no group
  membership or fan-out protocol in this plugin.
- Delivery is best-effort gossip without per-message acknowledgements. `send()` returns a
  success receipt once the gossip frame is handed to iroh.
- The loopback transport is for tests and local demos only.

## License

MIT — see the repository root `LICENSE`.
