# bjnp

**用 Rust 实现的 Canon BJNP 网络打印传输协议**（参考 `cups-bjnp` 等开源实现的协议行为；本项目按 GPL-2.0-or-later 分发）。

BJNP（Bubble Jet Network Protocol）是 Canon 打印机用的私有网络协议，跑在 **UDP/TCP 8611**：
发现、作业控制、状态查询走 **UDP**；打印数据走 **TCP**。

## 协议要点

包头 16 字节（多字节字段为大端）：

```
0   4   magic  "BJNP"
4   1   dev_type   (0x01 打印命令 / 0x02 扫描命令 / 0x81 打印响应)
5   1   cmd_code
6   2   unknown (0)
8   2   seq_no
10  2   session_id
12  4   payload_len
```

命令：

| 命令 | 值 | 通道 |
|---|---|---|
| 发现 | `0x01` | UDP 广播 |
| 作业详情（拿 session_id） | `0x10` | UDP |
| 关闭作业 | `0x11` | UDP |
| 打印数据 | `0x21` | TCP |
| 状态 | `0x20` | UDP |
| 身份（IEEE-1284） | `0x30` | UDP |

打印流程：`作业详情(UDP) → 拿 session_id → TCP 连接 8611 → 分块发 CMD_TCP_PRINT（每包 ≤4096，按 BJL 命令边界切分）→ 每包读回 ack（16 字节头 + 4 字节接收计数）→ 关闭(UDP)`。

实现要点：

- ack 校验 `session_id` 与 `seq_no`，避免把其它会话的延迟 ack 当成功；
- `accepted == 0` 视为打印机忙，退避重试；`0 < accepted < len` 时从已接收
  位置**断点续传**剩余字节；
- TCP 读写均设 120s 超时（`ACK_TIMEOUT`），避免打印机不读取时永久阻塞；
- UDP 响应校验源地址/端口，发现只接受来自 8611 端口的响应。

## 用法

```bash
cargo build --release
./target/release/bjnp discover                 # 发现局域网内的 Canon 打印机
./target/release/bjnp id 192.0.2.10        # IEEE-1284 标识
./target/release/bjnp status 192.0.2.10    # 状态（XML）
./target/release/bjnp print 192.0.2.10 page.bjl   # 打印 Canon 光栅数据
```

作为库：

```rust
use paperline::bjnp::{discover, get_id, PrintSession};
```

## 状态

| 功能 | 状态 |
|---|---|
| 发现 / 身份 / 状态 | ✅ 实测通过（Canon G3800） |
| 作业建立 / 打印分包+ack / 关闭 | ✅ 本地 mock 打印机端到端通过（`tests/bjnp_print_path.rs`，含部分 ack / 错误 session / 错误 seq 用例） |
| 真机出纸 | ✅ 实测通过（Canon G3800，彩色/黑白、PDF/图片，含 iPhone AirPrint） |

> 打印数据应为 Canon 驱动链（`rastertocanonij` + `cmdtocanonij2`）产生的数据；
> 也可以直接发 Canon 的 BJL/IVEC 光栅流。
>
> 本地验证打印路径（不接真机）：`cargo test --test bjnp_print_path`
> （测试内置一个 mock BJNP 打印机）。

## 与现有实现的关系

- 传输层行为参考了 `cups-bjnp`（GPL-2.0-or-later）的协议实现与抓包结果；本项目是其参考实现/衍生作品，按 GPLv2+ 分发。
- Canon 官方 `cnijfilter2` 驱动（GPL-2.0）是另一套完整实现；本项目不包含其专有二进制，可作对照。
