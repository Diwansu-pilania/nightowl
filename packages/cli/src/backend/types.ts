/**
 * Types for data exchanged with the Rust backend (`backend/`). They mirror the
 * JSON the backend sends; see backend/src/server.rs for the protocol.
 */

export type ProviderId = "openrouter" | "ollama";
export const PROVIDERS: readonly ProviderId[] = ["openrouter", "ollama"];
export type ModelSelection = { provider: ProviderId; model: string };

/** The active provider configuration. The backend never sends the API key. */
export type AppConfig = ModelSelection & {
    baseURL: string;
    contextWindow?: number;
    maxOutputTokens?: number;
};

export type MessageStatus = "streaming" | "completed" | "interrupted" | "failed";

export type SessionMessage = {
    id: string;
    sessionId: string;
    turnId: string;
    role: "user" | "assistant";
    content: string;
    status: MessageStatus;
    createdAt: number;
    provider?: ProviderId;
    model?: string;
    error?: string;
    interrupted?: boolean;
};

export type Session = {
    id: string;
    workspace: string;
    title: string;
    createdAt: number;
    updatedAt: number;
    selection?: ModelSelection;
};

export type ContextOverride = { contextWindow: number; maxOutputTokens: number };
export type ContextState = { notes: string; forceCompact: boolean; overrides: Record<string, ContextOverride> };
export type ContextBudget = ContextOverride & { inputBudget: number; safetyMargin: number; source: string };
export type Excerpt = { messageId: string; role: "user" | "assistant"; start: number; end: number; text: string; interrupted: boolean };
export type ContextReport = {
    algorithm: "local-excerpts-v1"; notes: string;
    budget: ContextBudget; estimatedTokens: number; originalTokens: number;
    retainedIds: string[]; sourceIds: string[]; excludedIds: string[];
    excerpts: Excerpt[]; summary: string; compacted: boolean;
};
export type ContextRecord = ContextReport & ModelSelection & { id: string; createdAt: number; messageId?: string };

export type SessionSnapshot = {
    config: AppConfig;
    session: Session;
    messages: SessionMessage[];
    status: "idle" | "streaming";
    /** A persistence failure blocks further sends; never silently continue without saving. */
    storageError: string | null;
    contextState: ContextState;
    lastContext: ContextRecord | null;
    contextError: string | null;
    /** Budget for the selected model and its saved limits; null if the limits are invalid. */
    budget: ContextBudget | null;
};

export type ModelInfo = ModelSelection & { name: string; contextLength?: number; maxOutputTokens?: number; tools?: boolean };

/** What the UI may know about provider setup. Never includes the key itself. */
export type ProviderState = {
    hasEnvironmentSelection: boolean;
    hasConfiguration: boolean;
    hasApiKey: boolean;
    ollamaBaseURL: string;
    credentialSource: string;
};

/** Same key format the backend uses for per-model limits. */
export const selectionKey = (selection: ModelSelection) => JSON.stringify([selection.provider, selection.model]);
