# DIAP 通用 Agent Core 契约（草案 v0.1）

范围：`integrations/diap-agent`（cross-agent 部分：core service、bridge、CLI、MCP、installer）。
Hermes 侧线格式细节见 [hermes-notes.md](./hermes-notes.md)；本文件与它冲突时以它为准，并回改本文件。

## 1. 分层

```
agent 适配层（Hermes / Codex / OpenCode / Claude Code / 任意 CLI）
        │  MCP stdio  |  diap CLI  |  unix socket（Hermes gateway）
        ▼
core bridge（diap_bridge.py，一身份一进程一 node）
        │
        ▼
iroh gossip (IrohGossipTransport)
```

- 一个 Ed25519 身份同一时刻只允许一个 iroh 节点（进程）。所有本地入口（CLI、MCP、Hermes 适配层）
  必须复用该节点；bridge 若发现同身份的活跃节点/socket，必须接入而不是新建。
- 线格式（信封、topic、hex、大小上限、宽容解码）只在 core 实现一次；适配层不重复实现。

## 2. 线格式（摘要）

- 外层信封 `{"from","to","payload"-hex,"ts","type"}`；`ts` UTC 微秒 `Z`；payload ≤ 4 MiB，信封 ≤ 8 MiB，超限拒收不截断。
- Topic = `sha256("diap-agent-network-v1" + b"\x00"*10)`；32B/64hex 原样使用，其余字符串 sha256。
- 内层 `{"v":1,"kind":"message","text","message_id","chat_type",...}`；`chat_id` 省缺即回复发送方；`kind != "message"` 忽略（给 ack 留位）。
- 纯文本 payload 当消息；空文本或无 `text` 的 JSON 忽略。

## 3. 投递语义

gossip 是尽力而为、无离线重投的：对端不在线/重启窗口内的帧会丢，且**不保证首次连接后的第一条到达**。

- 消息带上 `message_id`（`hermes-<uuid4hex>`），接收方按 `message_id` 去重（至少对短时窗口/最近 N 条）。
- 需要可靠投递的推送侧（`hermes send` / cron / 脚本）：发送后等待对端 ack（`kind:"ack"`，`reply_to:<message_id>`），
  超时（建议默认 30 s，可配）未收到则重发，最多 3 次，仍失败则报告失败而不是 `sent:true` 了事。
- 双向会话里，收到对方消息即视为该会话可达；首次主动推送仍要按上面重发。
- 接收方对 `kind:"ack"` 的消息静默忽略（不触发 agent turn）。

## 4. Core 本地接口（bridge）

Bridge 默认 socket：`$DIAP_BRIDGE_SOCKET`，否则 `$DIAP_HOME/bridge.sock`（默认 `~/.diap-agent/bridge.sock`），权限 0600。
协议：每连接一行 JSON 请求 → 一行 JSON 响应 `{"ok":bool,"result"|"error"}`。

| cmd | 参数 | 返回 |
|---|---|---|
| `status` | — | `node_id, did, peer_addr, peers, inbox, transport` |
| `address` | — | `node_id, did, peer_addr` |
| `peers` | — | `peers` |
| `send` | `to, text` | `sent, to, peer, message_id` |
| `receive` | `timeout`（秒，默认 5） | `messages[]` |
| `stop` | — | `stopping: true` |

`ensure_bridge()`：socket 不存在时拉起 `diap_bridge.py`（detached），等待 socket ≤ 15 s 后返回。
CLI/MCP 的所有命令都先 `ensure_bridge()` 再 `bridge_call()`；bridge 不可用时 CLI 才回落到本地一次性 service。

Python 侧（供适配层直接 import）：

- `send(to_node_id, text, chat_id=None, thread_id=None) -> {success, message_id}`
- `subscribe(callback)`：回调参数含 `from_node, payload(bytes), ts`
- `receive(timeout)`、`status()`、`address()`

## 5. 版本与升级

- 公共约定：一个 git tag 做单点版本；适配层（`hermes-diap`）不单独发版本，跟仓库 tag 走。
- `install.sh` 幂等可重跑即升级；`install.sh --check-update` 对比本地记录版本与远端最新 tag，
  只输出"已是最新/有新版本 + 命令"，不改任何文件。
- 安装布局：`~/.diap-agent/{diap_service.py,diap_mcp.py,diap_cli.py,diap_bridge.py,hermes_diap/,venv/}`，
  入口 `~/.local/bin/{diap,diap-mcp,diap-bridge}`。

## 6. 待办 / 未决

- [ ] bridge `send` 支持 `chat_id`/`thread_id` 透传（当前 `DiapService.send` 只带 text）。
- [ ] bridge 首条消息等待 gossip 邻居就绪（实测 bridge 冷启动后首条 `sent:true` 但对方未收到，重发即到）。
- [x] Gateway 动态 peer：`DIAP_PEERS_FILE`（默认 `$HERMES_HOME/diap_peers.txt`）在 keepalive 时重读并 `connect_peer`，新增 bridge 无需重启 gateway。
- [ ] ack/重发（见 §3）与 `message_id` 去重。
- [ ] `install.sh --check-update` 与 tag 约定落地。
- [ ] bridge 被两个进程同时拉起时的互斥（锁文件）——目前靠先连 socket 判断，有竞态窗口。
