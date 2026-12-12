# myde-unix-socket

高性能的 Node.js Unix socket 库，使用 Rust (Neon) 实现，支持文件描述符传递 (SCM_RIGHTS)。

## 特性

- 🚀 **高性能** - 使用 Rust 实现，基于 poll 事件循环
- ⏳ **非阻塞写** - 内核缓冲写满时不会阻塞事件循环，剩余数据留在 stream 缓冲，可写后自动继续
- 📁 **文件描述符传递** - 支持通过 Unix socket 传递文件描述符 (SCM_RIGHTS)
- 🔍 **对方pid获取** - 读取连接对方的 pid，在确认身份时非常有用
- 📡 **事件驱动** - 基于 `data` 事件接收数据
- 🏗 **TypeScript** - 完整的类型定义
- 📦 **开箱即用** - 无需编译/重编译，npm 包自带 linux-x64 和 linux-arm64 预编译二进制，运行时按 CPU 架构自动选择

## 安装

```bash
pnpm add myde-unix-socket
```

## 快速开始

### 服务器

```typescript
import { UServer, USocket } from "myde-unix-socket";

const server = new UServer();
server.listen("/tmp/my-socket");

server.on("connection", (socket) => {
    socket.on("data", (data: Buffer, fds: number[]) => {
        console.log("Received:", data.toString());
    });

    socket.write(Buffer.from("Hello!"));
});

server.resume(); // 开始接受连接
```

### 客户端

```typescript
import { USocket } from "myde-unix-socket";

const client = new USocket("/tmp/my-socket");

client.on("data", (data: Buffer, fds: number[]) => {
    console.log("Received:", data.toString());
});

client.on("connect", () => {
    client.write(Buffer.from("Hello Server!"));
});
```

### 事件驱动接收数据

```typescript
const server = new UServer();
server.listen("/tmp/test");
server.resume();

server.on("connection", (socket) => {
    socket.on("data", (data: Buffer, fds: number[]) => {
        console.log("Data:", data.toString());
        console.log("FDs:", fds);
    });
});

const client = new USocket("/tmp/test");
client.write(Buffer.from("message1"));
client.write(Buffer.from("message2"));
```

### 文件描述符传递

```typescript
import * as fs from "fs";

// 服务器
server.on("connection", (socket) => {
    socket.on("data", (data, fds) => {
        if (fds.length > 0) {
            const content = fs.readFileSync(fds[0], "utf-8");
            console.log(content);
            fs.closeSync(fds[0]);
        }
    });
});

// 客户端
const fd = fs.openSync("/tmp/file.txt", "r");
client.write({ data: Buffer.from("fd"), fds: [fd] });
fs.closeSync(fd);
```

### 写入与背压

底层 socket 是非阻塞的。写入超过内核缓冲的数据时 `write()` 会立即返回，剩余数据由 stream 缓存，可写后自动继续，不会阻塞事件循环。需要知道何时写完时使用写入回调：

```typescript
client.write(bigBuffer, (err) => {
    if (err) console.error(err);
    else console.log("written");
});
```

## 构建

```bash
pnpm install
pnpm run build
pnpm test
```

**脚本:**

- `pnpm run build` - 完整构建
- `pnpm run build:rust` - 构建 Rust 模块
- `pnpm run build:ts` - 构建 TypeScript
- `pnpm test` - 运行测试
- `pnpm run test:rust` - 运行 Rust 测试

## 技术栈

- **Rust** + **nix** - Unix socket 实现
- **Neon** - Rust/Node.js 桥接
- **Vite** - 打包
- **Vitest** - 测试

## 相关项目

[usocket](https://github.com/jhs67/usocket) 参考
