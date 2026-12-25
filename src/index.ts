import { Duplex } from "stream";
import { EventEmitter } from "events";
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// 加载原生模块：CJS 构建中 __filename 可用；ESM 中回退到 import.meta.url。
const require = createRequire(
	typeof __filename === "string" ? __filename : import.meta.url,
);

const packageRoot =
	typeof __dirname === "string"
		? join(__dirname, "..")
		: dirname(dirname(fileURLToPath(import.meta.url)));

const prebuilt = join(
	packageRoot,
	"prebuilds",
	`${process.platform}-${process.arch}`,
	"index.node",
);
const legacy = join(packageRoot, "index.node");

if (!existsSync(prebuilt) && !existsSync(legacy)) {
	throw new Error(
		`myde-unix-socket: 没有 ${process.platform}-${process.arch} 的原生模块，请先运行 npm run build:rust`,
	);
}

const native = require(existsSync(prebuilt) ? prebuilt : legacy);

interface NativeUSocketWrap {
	// 构造函数，接收回调函数
	(callback: (event: string, data?: any) => void): NativeUSocketWrap;
	connect(path: string): number;
	get_pid(): number;
	adopt(fd: number): void;
	/** 返回写入字节数；-1 表示 EAGAIN，等 drain 事件后再继续。 */
	write(data?: Buffer, fds?: number[]): number | Error;
	read(size: number): { data: Buffer | null; fds: number[] };
	resume(): void;
	pause(): void;
	startPolling(): void;
	shutdown(): void;
	close(): void;
}

interface NativeUServerWrap {
	// 构造函数，接收回调函数
	(callback: (event: string, fd?: number) => void): NativeUServerWrap;
	listen(path: string, backlog: number): number;
	resume(): void;
	pause(): void;
	startAccepting(): void;
	close(): void;
}

export interface USocketOptions {
	fd?: number;
	path?: string;
	allowHalfOpen?: boolean;
}

export interface USocketWriteChunk {
	data?: Buffer;
	fds?: number[];
}

interface PendingWrite {
	data?: Buffer;
	fds?: number[];
	onWritten?: () => void;
	callback: (err?: Error | null) => void;
}

// USocket 事件类型
export interface USocketEvents {
	data: (data: Buffer, fds: number[]) => void;
	connect: () => void;
	end: () => void;
	close: () => void;
	error: (err: Error) => void;
	drain: () => void;
	finish: () => void;
}

// UServer 事件类型
export interface UServerEvents {
	connection: (socket: USocket) => void;
	listening: () => void;
	close: () => void;
	error: (err: Error) => void;
}

// USocket - 继承 Duplex 流
export class USocket extends Duplex {
	fd?: number;
	pid?: number;
	private _wrap: any = null;
	private _endReceived: boolean = false;
	private _pendingWrite: PendingWrite | null = null;
	private _flushScheduled: boolean = false;
	private _fds: number[] = [];

	constructor(opts?: USocketOptions | string) {
		const options = typeof opts === "string" ? { path: opts } : opts;
		super({ writableObjectMode: true, allowHalfOpen: options?.allowHalfOpen ?? false });

		if (options?.fd || options?.path) {
			this.connect(options);
		}
	}

	// 事件类型定义
	on<K extends keyof USocketEvents>(event: K, listener: USocketEvents[K]): this;
	on(event: string, listener: (...args: any[]) => void): this;
	on(event: string | symbol, listener: (...args: any[]) => void): this {
		return super.on(event, listener);
	}

	once<K extends keyof USocketEvents>(
		event: K,
		listener: USocketEvents[K],
	): this;
	once(event: string, listener: (...args: any[]) => void): this;
	once(event: string | symbol, listener: (...args: any[]) => void): this {
		return super.once(event, listener);
	}

	emit<K extends keyof USocketEvents>(
		event: K,
		...args: Parameters<USocketEvents[K]>
	): boolean;
	emit(event: string | symbol, ...args: any[]): boolean {
		return super.emit(event, ...args);
	}

	write(
		chunk: Buffer | Uint8Array | string | USocketWriteChunk,
		cb?: (error: Error | null | undefined) => void,
	): boolean;
	write(
		chunk: Buffer | Uint8Array | string | USocketWriteChunk,
		encoding: BufferEncoding,
		cb?: (error: Error | null | undefined) => void,
	): boolean;
	write(chunk: any, encoding?: any, cb?: any): boolean {
		if (!this._wrap) {
			const callback = typeof encoding === "function" ? encoding : cb;
			if (typeof callback === "function") {
				const err = new Error("USocket not connected");
				process.nextTick(() => callback(err));
				return false;
			}
		}
		return super.write(chunk, encoding, cb);
	}

	connect(opts: USocketOptions | string, cb?: () => void): void {
		if (this._wrap) {
			throw new Error("connect on already connected USocket");
		}

		if (typeof opts === "string") {
			opts = { path: opts };
		}

		if (typeof cb === "function") {
			this.once("connect", cb);
		}

		// 创建 wrap - 注意：native.USocketWrap 是一个函数，不是构造函数
		this._wrap = native.USocketWrap() as NativeUSocketWrap;
		this._endReceived = false;
		this._pendingWrite = null;
		this._flushScheduled = false;
		this._fds = [];

		// 设置回调 - 使用包装函数以便重新设置
		this._setupCallback();

		if (typeof opts.fd === "number") {
			native.USocketWrap_adopt(this._wrap, opts.fd);
			this.fd = opts.fd;
			native.USocketWrap_start_polling(this._wrap);
			this._tryGetPid();
			// 立即触发 connect 事件
			process.nextTick(() => this.emit("connect"));
			return;
		}

		if (typeof opts.path !== "string") {
			throw new Error("USocket#connect expects string path");
		}

		const result = native.USocketWrap_connect(this._wrap, opts.path);
		this.fd = result;
		native.USocketWrap_start_polling(this._wrap);
		this._tryGetPid();
		// 立即触发 connect 事件
		process.nextTick(() => this.emit("connect"));
	}

	private _tryGetPid(): void {
		if (this._wrap) {
			try {
				this.pid = native.USocketWrap_get_pid(this._wrap);
			} catch (e) {
				// ignore error
			}
		}
	}

	private _setupCallback(): void {
		if (!this._wrap) return;
		native.USocketWrap_set_callback(this._wrap, this._wrapEvent.bind(this));
	}

	private _wrapEvent(event: string, data?: any, fds?: number[]): void {
		if (!this._wrap) return;

		// 立即重新设置回调以支持多次触发
		if (event !== "end" && event !== "error") {
			try {
				native.USocketWrap_set_callback(this._wrap, this._wrapEvent.bind(this));
			} catch (e) {
				// wrap 可能已经被销毁，忽略错误
			}
		}

		if (event === "data") {
			// 有数据可读
			if (fds && fds.length > 0) {
				this._fds = this._fds.concat(fds);
			}

			if (data && Buffer.isBuffer(data) && data.length > 0) {
				// 触发 data 事件
				this.emit("data", data, fds || []);
			} else if (!data || (Buffer.isBuffer(data) && data.length === 0)) {
				this._handlePeerEnd();
			}
		}

		if (event === "drain") {
			this._flushWrite();
		}

		if (event === "end") {
			this._handlePeerEnd();
		}

		if (event === "error") {
			const err = data instanceof Error ? data : new Error(String(data ?? "USocket error"));
			this._failPendingWrite(err);
			this.destroy(err);
		}
	}

	/** 对端 EOF：先让 readable 侧正常发 end，再让未完成的写失败，避免吞掉生命周期事件 */
	private _handlePeerEnd(): void {
		if (this._endReceived || this.destroyed) return;
		this._endReceived = true;
		if (this._wrap) {
			try {
				native.USocketWrap_pause(this._wrap);
			} catch {
				// wrap 可能已经关闭
			}
		}
		this.push(null);
		// push(null) 在非 flowing 模式下不会立即 emit end，这里恢复流动确保上层总能收到
		this.resume();
		// 放到下一轮事件循环，确保 end 先于写失败触发的 error/close
		setImmediate(() => {
			if (this.destroyed) return;
			this._failPendingWrite(new Error("USocket closed before write completed"));
		});
	}

	_read(size: number): void {
		if (this._wrap && !this._endReceived) {
			native.USocketWrap_resume(this._wrap);
		}
		// Duplex 要求返回 void，但我们不需要做任何事
	}

	_write(
		chunk: Buffer | { callback?: () => void; data: Buffer; fds?: number[] },
		encoding: string | null,
		callback: (err?: Error | null) => void,
	): void {
		if (!this._wrap) {
			callback(new Error("USocket not connected"));
			return;
		}

		let data: Buffer | undefined;
		let fds: number[] | undefined;
		let cb: (() => void) | undefined;

		if (Buffer.isBuffer(chunk)) {
			data = chunk;
		} else {
			cb = chunk.callback;
			data = chunk.data;
			fds = chunk.fds;
		}

		if (data && !Buffer.isBuffer(data)) {
			callback(new Error("USocket data needs to be a buffer"));
			return;
		}
		if (fds && !Array.isArray(fds)) {
			callback(new Error("USocket fds needs to be an array"));
			return;
		}
		if (cb && typeof cb !== "function") {
			callback(new Error("USocket write callback needs to be a function"));
			return;
		}
		if (!data && !fds) {
			callback(new Error("USocket write needs a data or fds"));
			return;
		}

		this._pendingWrite = { data, fds, onWritten: cb, callback };
		this._flushWrite();
	}

	// 尽可能写出待写数据；遇到 EAGAIN 时保留剩余部分，等 native 的 drain 事件继续。
	private _flushWrite(): void {
		const pending = this._pendingWrite;
		if (!pending || !this._wrap) {
			return;
		}

		// 每轮最多写 1MB，且单次 sendmsg 不超过 256KB：
		// 对端读得很快时内核可能一次写走很多数据，限制后事件循环才有机会喘气
		const MAX_CHUNK = 256 * 1024;
		let budget = 1024 * 1024;
		while (budget > 0) {
			const chunk =
				pending.data && pending.data.length > MAX_CHUNK
					? pending.data.subarray(0, MAX_CHUNK)
					: pending.data;
			const r = native.USocketWrap_write(
				this._wrap,
				chunk,
				pending.fds,
			);
			if (r instanceof Error) {
				this._pendingWrite = null;
				pending.callback(r);
				return;
			}

			if (r < 0) {
				// EAGAIN：native 已标记写积压，可写时会发 drain
				return;
			}

			if (r === 0 && pending.data && pending.data.length > 0) {
				// 防御：非阻塞 sendmsg 对非空负载不会返回 0，避免死循环
				return;
			}

			if (!pending.data || r >= pending.data.length) {
				this._pendingWrite = null;
				if (pending.onWritten) pending.onWritten();
				pending.callback();
				return;
			}

			// 部分写入：SCM_RIGHTS 随第一条消息已送达，重试不能再带 fd
			pending.data = pending.data.subarray(r);
			pending.fds = undefined;
			budget -= r;
		}

		if (!this._flushScheduled) {
			this._flushScheduled = true;
			setImmediate(() => {
				this._flushScheduled = false;
				this._flushWrite();
			});
		}
	}

	private _failPendingWrite(err: Error): void {
		const pending = this._pendingWrite;
		if (!pending) {
			return;
		}
		this._pendingWrite = null;
		pending.callback(err);
	}

	read(size?: number, fdSize?: number | null): any {
		if (!this._wrap) return null;

		if (typeof fdSize === "undefined") {
			return super.read(size);
		}

		if (fdSize === null) {
			fdSize = this._fds.length;
		} else if (this._fds.length < fdSize) {
			return null;
		}

		const data = super.read(size);
		if (size && !data) return data;

		const fds = this._fds.splice(0, fdSize);
		return { data, fds };
	}

	// 本地写完（end）后关闭原生写端；等可读侧结束后由 Duplex 自动销毁并 emit close
	_final(callback: (err?: Error | null) => void): void {
		const wrap = this._wrap;
		if (!wrap) {
			callback();
			return;
		}
		try {
			native.USocketWrap_shutdown(wrap);
			this.read(0);
			callback();
		} catch (e) {
			callback(e instanceof Error ? e : new Error(String(e)));
		}
	}

	// 销毁时关闭原生 wrap/fd，并把错误交给 Duplex 统一 emit error/close
	_destroy(err: Error | null, callback: (err?: Error | null) => void): void {
		const wrap = this._wrap;
		this._wrap = null;
		let destroyErr = err;
		if (wrap) {
			try {
				native.USocketWrap_close(wrap);
			} catch (e) {
				destroyErr ??= e instanceof Error ? e : new Error(String(e));
			}
		}
		this._failPendingWrite(
			destroyErr ?? new Error("USocket destroyed before write completed"),
		);
		callback(destroyErr);
	}
}

// UServer - 继承 EventEmitter
export class UServer extends EventEmitter {
	fd?: number;
	listening: boolean = false;
	paused: boolean = false;
	private _wrap: any = null;

	constructor() {
		super();
	}

	// 事件类型定义
	on<K extends keyof UServerEvents>(event: K, listener: UServerEvents[K]): this;
	on(event: string, listener: (...args: any[]) => void): this;
	on(event: string | symbol, listener: (...args: any[]) => void): this {
		return super.on(event, listener);
	}

	once<K extends keyof UServerEvents>(
		event: K,
		listener: UServerEvents[K],
	): this;
	once(event: string, listener: (...args: any[]) => void): this;
	once(event: string | symbol, listener: (...args: any[]) => void): this {
		return super.once(event, listener);
	}

	emit<K extends keyof UServerEvents>(
		event: K,
		...args: Parameters<UServerEvents[K]>
	): boolean;
	emit(event: string | symbol, ...args: any[]): boolean {
		return super.emit(event, ...args);
	}

	listen(path: string, backlog?: number, cb?: () => void): void;
	listen(path: { path: string; backlog?: number }, cb?: () => void): void;
	listen(path: string, cb?: () => void): void;
	listen(path: any, backlog?: any, cb?: any): void {
		if (this._wrap || this.listening) {
			throw new Error("listen on already listened UServer");
		}

		if (typeof path === "object") {
			backlog = path.backlog;
			path = path.path;
			cb = backlog;
		} else if (typeof backlog === "function") {
			cb = backlog;
			backlog = 0;
		}

		backlog = backlog || 16;

		if (typeof path !== "string") {
			throw new Error("UServer expects valid path");
		}

		if (typeof cb === "function") {
			this.once("listening", cb);
		}

		// 创建 wrap - 注意：native.UServerWrap 是一个函数，不是构造函数
		this._wrap = native.UServerWrap() as NativeUServerWrap;

		// 设置回调
		this._setupCallback();

		const result = native.UServerWrap_listen(this._wrap, path, backlog);
		this.fd = result;
		this.listening = true;
		this.emit("listening");

		native.UServerWrap_start_accepting(this._wrap);

		if (!this.paused) {
			this.resume();
		}
	}

	private _setupCallback(): void {
		if (!this._wrap) return;
		native.UServerWrap_set_callback(this._wrap, this._wrapEvent.bind(this));
	}

	private _wrapEvent(event: string, fd?: number): void {
		// 立即重新设置回调以支持多次触发
		// 只在 wrap 仍然有效时重新设置
		if (this._wrap) {
			try {
				native.UServerWrap_set_callback(this._wrap, this._wrapEvent.bind(this));
			} catch (e) {
				// wrap 可能已经被销毁，忽略错误
			}
		}

		if (event === "accept") {
			const socket = new USocket({ fd: fd! });
			this.emit("connection", socket);
		}

		if (event === "error") {
			this.emit("error", new Error(`Server error: ${fd}`));
		}
	}

	pause(): void {
		this.paused = true;
		if (this.listening && this._wrap) {
			native.UServerWrap_pause(this._wrap);
		}
	}

	resume(): void {
		this.paused = false;
		if (this.listening && this._wrap) {
			native.UServerWrap_resume(this._wrap);
		}
	}

	close(): void {
		if (!this._wrap) return;
		native.UServerWrap_close(this._wrap);
		this._wrap = null;
		this.listening = false;
		this.emit("close");
	}
}

export default {
	USocket,
	UServer,
};
