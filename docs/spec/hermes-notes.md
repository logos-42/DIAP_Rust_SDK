# Hermes 侧字段要求（spec 补充）

来源：`integrations/hermes-diap/protocol.py`、`adapter.py`（当前 `47d4fd2`）。
任何 agent 的 core bridge 都要能收发下面这套线格式，Hermes 才能直接接上。

## 1. Gossip 信封（外层）

UTF-8 JSON 对象，与 `diap.iroh_communicator.IrohMessage` 线兼容：

```json
{"from":"<64hex>","to":"<64hex|空>","payload":"<hex of inner bytes>","ts":"2026-12-30T11:46:54.123456Z","type":"default"}
```

| 字段 | 规则 |
|---|---|
| `from` | 发送方 iroh node ID，64 位小写 hex |
| `to` | 目标 node ID；空串表示广播/不指定。Hermes 出站总是显式填对端 node |
| `payload` | 内层文档的 hex（不是 base64） |
| `ts` | ISO-8601 UTC，微秒 + `Z` |
| `type` | 默认 `"default"`，Hermes 不改它 |
| 上限 | payload ≤ 4 MiB，信封 ≤ 8 MiB；超限直接拒收（抛错，不截断） |

Topic：`sha256(b"diap-agent-network-v1" + b"\x00" * 10)`（原常量 31 字节，SDK 会再哈希一次，必须保持逐字节一致）。
若传入 32 字节 bytes 或 64 位 hex，则原样使用；其它字符串一律 sha256。

Node ID 规范化：允许 `diap:` 前缀，转小写，必须 64 位 hex。
Peer 地址形式：`node_id[@relay_url][#direct1,direct2]`；`hex_to_base32` 给 gossip bootstrap 用（base32、去 padding）。

## 2. 内层 Payload（`hermes.message`）

```json
{"v":1,"kind":"message","text":"...","message_id":"hermes-<uuid4hex>","chat_type":"dm",
 "thread_id":null,"reply_to":null,"chat_id":null,"chat_name":null,"user_name":null,"from_did":null}
```

必填：`text`(str)、`message_id`(str)、`chat_type`。可选字段为 null/缺省时不出现在 JSON 里。

- `chat_type` ∈ `dm | group | channel | forum`，其它值视为非法消息。
- `chat_id`：**省略/空 = 回复发送方本人（1:1）**；写了就必须是 node ID（群或协调者的 node），因为回复是 gossip 到那个 node 的。
- `kind`：缺省或 `"message"` 才当聊天消息；其它值（如未来的 ack）→ 解码返回 `None`，静默忽略。
- 宽容解码：内层不是 JSON 而是纯 UTF-8 文本 → 当一条 `text` 消息；空文本 → 忽略；JSON 对象但无 `text` → 忽略。
- `from_did`：发送方 DID（`did:key:...`），网关上下文里是 `user_id_alt`。

## 3. 出站路径（Hermes 特有，其它 agent 可省）

Hermes 有两条发送路径，core bridge 要能同时满足：

1. **网关内**（主路径）：gateway 进程持有唯一 iroh 节点，入站 gossip → `hermes.message` payload 解成 Inbound，回复走同一节点 gossip 出去。
2. **进程外**（`hermes send` / cron）：`standalone_send` 先连网关的 unix 发送 socket
   （`$DIAP_SEND_SOCKET`，默认 `$HERMES_HOME/diap_send.sock`），一行 JSON `{chat_id,text,thread_id}` 进、一行 JSON `{success,...}` 出，超时 20s；
   拿不到 socket 才回落到"短命节点自己发完就关"。

**硬约束：同一 Ed25519 身份不能同时起两个 iroh 节点**（会当同一 node ID 抢 gossip mesh，表现为 `sent` 成功但对端收不到）。
所以 bridge/CLI 必须"有网关就复用网关连接"，不能无条件自建节点——`diap_bridge.py` 的单节点方案正是为此。

## 4. 给 core bridge 的最小接口（Hermes 侧只需要这两个）

- `send(to_node_id, text, chat_id=None, thread_id=None) -> {success}`
- `subscribe(callback)`：入站回调拿到 `from_node`、`payload`（内层原始 bytes）、`ts`

其它字段（信封、topic、hex、上限、宽容解码）由 core 统一处理，Hermes 适配层不重复实现。
