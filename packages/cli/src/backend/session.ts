import type { Backend } from "./process";
import type { AppConfig, ContextOverride, ContextReport, ModelInfo, ModelSelection, ProviderId, ProviderState, Session, SessionSnapshot } from "./types";

/** Fast models send many tiny deltas; drawing about 30 times a second is enough. */
const DELTA_FLUSH_MS = 33;

/**
 * A local mirror of the backend's session snapshot, kept current by its
 * events, plus async wrappers for its commands. React reads it through
 * `subscribe`/`getSnapshot` (useSyncExternalStore).
 */
export class SessionClient {
    private snapshot: SessionSnapshot;
    private readonly listeners = new Set<() => void>();
    private readonly deltas = new Map<string, string>();
    private flushTimer: ReturnType<typeof setTimeout> | null = null;

    private constructor(private readonly backend: Backend, initial: SessionSnapshot) {
        this.snapshot = initial;
        backend.onEvent((event) => {
            if (event.event === "snapshot") {
                // It already contains every delta sent before it.
                this.discardDeltas();
                this.update(this.reuseMessages(event.data as SessionSnapshot));
            } else if (event.event === "delta") {
                const { messageId, text } = event.data;
                this.deltas.set(messageId, (this.deltas.get(messageId) ?? "") + text);
                this.flushTimer ??= setTimeout(() => this.flushDeltas(), DELTA_FLUSH_MS);
            } else {
                this.flushDeltas();
                this.update({ ...this.snapshot, status: "idle", storageError: event.data.message });
            }
        });
    }

    static async open(backend: Backend, options: { cwd: string; sessionId?: string; startNew?: boolean }) {
        const opened = await backend.request<{ snapshot: SessionSnapshot; providers: ProviderState; configProblem: string | null }>("open", options);
        return { session: new SessionClient(backend, opened.snapshot), providers: new ProviderClient(backend, opened.providers), configProblem: opened.configProblem };
    }

    private discardDeltas() {
        if (this.flushTimer) clearTimeout(this.flushTimer);
        this.flushTimer = null;
        this.deltas.clear();
    }

    private flushDeltas() {
        const deltas = new Map(this.deltas);
        this.discardDeltas();
        if (deltas.size === 0) return;
        this.update({ ...this.snapshot, messages: this.snapshot.messages.map((m) => deltas.has(m.id) ? { ...m, content: m.content + deltas.get(m.id) } : m) });
    }

    /** Keeps the identity of unchanged messages so React does not redraw them. */
    private reuseMessages(next: SessionSnapshot): SessionSnapshot {
        const known = new Map(this.snapshot.messages.map((m) => [m.id, m]));
        return { ...next, messages: next.messages.map((m) => {
            const old = known.get(m.id);
            return old && old.content === m.content && old.status === m.status && old.error === m.error && old.interrupted === m.interrupted ? old : m;
        }) };
    }

    private update(next: SessionSnapshot) {
        this.snapshot = next;
        for (const listener of this.listeners) listener();
    }

    getSnapshot = (): SessionSnapshot => this.snapshot;
    get config(): AppConfig { return this.snapshot.config; }

    subscribe = (listener: () => void) => {
        this.listeners.add(listener);
        return () => { this.listeners.delete(listener); };
    };

    /** Resolves false when the message was not accepted (busy, storage problem, or too large). */
    send = (text: string) => this.backend.request<boolean>("send", { text });
    stop = () => this.backend.request<null>("stop").then(() => undefined);
    reset = () => this.backend.request<boolean>("reset");
    listSessions = () => this.backend.request<Session[]>("sessions");
    resume = (id: string) => this.backend.request<null>("resume", { id }).then(() => undefined);
    rename = (title: string) => this.backend.request<null>("rename", { title }).then(() => undefined);
    exportSession = (path: string) => this.backend.request<null>("exportSession", { path }).then(() => undefined);
    importSession = (path: string) => this.backend.request<null>("importSession", { path }).then(() => undefined);
    switchModel = (selection: ModelSelection, options: { stopActive?: boolean; sessionId?: string } = {}) =>
        this.backend.request<null>("switchModel", { ...selection, stopActive: options.stopActive ?? false, sessionId: options.sessionId }).then(() => undefined);
    previewContext = () => this.backend.request<ContextReport>("previewContext");
    setNotes = (notes: string) => this.backend.request<null>("setNotes", { notes }).then(() => undefined);
    setContextLimits = (limits?: ContextOverride) => this.backend.request<null>("setContextLimits", { limits }).then(() => undefined);
    restoreFullContext = () => this.backend.request<null>("restoreFullContext").then(() => undefined);
    compact = () => this.backend.request<ContextReport>("compact");
}

/** Provider discovery and setup, performed by the backend. */
export class ProviderClient {
    constructor(private readonly backend: Backend, private current: ProviderState) {}

    get state() { return this.current; }
    get hasApiKey() { return this.current.hasApiKey; }
    get hasConfiguration() { return this.current.hasConfiguration; }
    get ollamaBaseURL() { return this.current.ollamaBaseURL; }
    get credentialSource() { return this.current.credentialSource; }

    models = (provider: ProviderId, signal?: AbortSignal, refresh = false) =>
        this.backend.request<ModelInfo[]>("providers.models", { provider, refresh }, signal);
    validate = (selection: ModelSelection, signal?: AbortSignal) =>
        this.backend.request<AppConfig>("providers.validate", { ...selection }, signal);
    configureKey = async (key: string, remember: boolean, signal?: AbortSignal) => {
        this.current = await this.backend.request<ProviderState>("providers.configureKey", { key, remember }, signal);
    };
    configureOllama = async (url: string, signal?: AbortSignal) => {
        this.current = await this.backend.request<ProviderState>("providers.configureOllama", { url }, signal);
    };
    rememberSelection = (selection: ModelSelection) =>
        this.backend.request<null>("providers.rememberSelection", { ...selection }).then(() => undefined);
}
