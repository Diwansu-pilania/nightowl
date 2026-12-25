import { existsSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import type { Subprocess } from "bun";

/**
 * The Rust backend runs as a child process and speaks line-delimited JSON-RPC
 * on stdin/stdout. Closing stdin makes it save any partial reply, release the
 * session and exit, so the conversation survives even if this process dies.
 */

export type BackendEvent =
    | { event: "snapshot"; data: unknown }
    | { event: "delta"; data: { messageId: string; text: string } }
    | { event: "closed"; data: { message: string } };

type Pending = { resolve: (value: unknown) => void; reject: (error: Error) => void };

async function* chunks(stream: ReadableStream<Uint8Array>) {
    const reader = stream.getReader();
    try {
        for (;;) {
            const { done, value } = await reader.read();
            if (done) return;
            yield value;
        }
    } finally { reader.releaseLock(); }
}

const EXE = process.platform === "win32" ? ".exe" : "";

/** Finds the backend: NIGHTOWL_BACKEND, next to a compiled nightowl, or a cargo build in this checkout. */
export function findBackend(env: Record<string, string | undefined> = process.env): string {
    const explicit = env.NIGHTOWL_BACKEND?.trim();
    if (explicit) return resolve(explicit);
    const name = `nightowl-backend${EXE}`;
    const repository = resolve(import.meta.dir, "..", "..", "..", "..", "backend", "target");
    const candidates = [join(dirname(process.execPath), name), join(repository, "release", name), join(repository, "debug", name)];
    const found = candidates.find((path) => existsSync(path));
    if (!found) throw new Error("The NightOwl backend is missing. Build it with: cargo build --release --manifest-path backend/Cargo.toml");
    return found;
}

export class Backend {
    private readonly child: Subprocess<"pipe", "pipe", "pipe">;
    private readonly pending = new Map<number, Pending>();
    private readonly listeners = new Set<(event: BackendEvent) => void>();
    private nextId = 1;
    private stderr = "";
    private exited = false;
    readonly done: Promise<void>;

    private constructor(path: string, env: Record<string, string | undefined>, cwd: string) {
        this.child = Bun.spawn([path, "serve"], { cwd, env, stdin: "pipe", stdout: "pipe", stderr: "pipe" });
        void this.readLines();
        void this.readErrors();
        this.done = this.child.exited.then(() => this.onExit());
    }

    static start(options: { path?: string; env?: Record<string, string | undefined>; cwd?: string } = {}): Backend {
        const env = options.env ?? process.env;
        return new Backend(options.path ?? findBackend(env), env, options.cwd ?? process.cwd());
    }

    private async readLines() {
        const decoder = new TextDecoder();
        let buffer = "";
        for await (const chunk of chunks(this.child.stdout)) {
            buffer += decoder.decode(chunk, { stream: true });
            let newline: number;
            while ((newline = buffer.indexOf("\n")) >= 0) {
                const line = buffer.slice(0, newline).trim();
                buffer = buffer.slice(newline + 1);
                if (line) this.receive(line);
            }
        }
    }

    private async readErrors() {
        const decoder = new TextDecoder();
        for await (const chunk of chunks(this.child.stderr)) this.stderr = (this.stderr + decoder.decode(chunk, { stream: true })).slice(-4000);
    }

    private receive(line: string) {
        let message: { id?: number; result?: unknown; error?: { message: string }; event?: string; data?: unknown };
        try { message = JSON.parse(line); } catch { return; }
        if (typeof message.id === "number") {
            const pending = this.pending.get(message.id);
            if (!pending) return;
            this.pending.delete(message.id);
            if (message.error) pending.reject(new Error(message.error.message));
            else pending.resolve(message.result);
        } else if (message.event === "snapshot" || message.event === "delta") {
            for (const listener of this.listeners) listener(message as BackendEvent);
        } else if (message.event === "error") {
            // The backend could not read a request, so it cannot say which one.
            this.rejectAll(new Error((message.data as { message?: string } | undefined)?.message ?? "Invalid backend request."));
        }
    }

    private rejectAll(error: Error) {
        for (const pending of this.pending.values()) pending.reject(error);
        this.pending.clear();
    }

    private onExit() {
        this.exited = true;
        const detail = this.stderr.trim().split("\n").findLast((line) => line.trim() && !line.startsWith("note:"));
        const error = new Error(`The NightOwl backend stopped${detail ? `: ${detail}` : "."} Restart NightOwl; saved conversations are kept.`);
        this.rejectAll(error);
        for (const listener of this.listeners) listener({ event: "closed", data: { message: error.message } });
    }

    onEvent(listener: (event: BackendEvent) => void) {
        this.listeners.add(listener);
        return () => { this.listeners.delete(listener); };
    }

    private write(value: unknown) {
        // A lone surrogate is legal in JS strings but not in the JSON the backend accepts.
        const line = JSON.stringify(value, (_, item) => typeof item === "string" ? item.toWellFormed() : item);
        // If the backend just died, onExit rejects the pending requests; ignore the pipe error itself.
        try {
            Promise.resolve(this.child.stdin.write(`${line}\n`)).catch(() => {});
            Promise.resolve(this.child.stdin.flush()).catch(() => {});
        } catch { /* closed pipe */ }
    }

    /** Sends a request. Aborting it asks the backend to cancel the work. */
    request<T>(method: string, params: Record<string, unknown> = {}, signal?: AbortSignal): Promise<T> {
        if (this.exited) return Promise.reject(new Error("The NightOwl backend is not running. Restart NightOwl."));
        if (signal?.aborted) return Promise.reject(new Error("Provider request cancelled."));
        const id = this.nextId++;
        return new Promise<T>((resolve, reject) => {
            const abort = () => {
                if (!this.pending.delete(id)) return;
                this.write({ id: this.nextId++, method: "cancel", params: { request: id } });
                reject(new Error("Provider request cancelled."));
            };
            signal?.addEventListener("abort", abort, { once: true });
            this.pending.set(id, {
                resolve: (value) => { signal?.removeEventListener("abort", abort); resolve(value as T); },
                reject: (error) => { signal?.removeEventListener("abort", abort); reject(error); },
            });
            this.write({ id, method, params });
        });
    }

    /** Ends stdin so the backend saves and exits; waits for it, then forces exit if needed. */
    // Longer than the backend's worst case: SQLite may wait 5 s for a lock, twice.
    async close(timeoutMs = 12_000) {
        if (!this.exited) {
            try { this.child.stdin.end(); } catch { /* already closed */ }
        }
        const timer = setTimeout(() => { if (!this.exited) this.child.kill(); }, timeoutMs);
        try { await this.done; } finally { clearTimeout(timer); }
    }

    /** For process-exit handlers, which cannot wait: the backend still saves on EOF. */
    closeSync() {
        if (this.exited) return;
        try { this.child.stdin.end(); } catch { /* already closed */ }
    }
}
