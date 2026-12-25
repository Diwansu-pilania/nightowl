import { createContext, useContext, useMemo, useState, useSyncExternalStore, type ReactNode } from "react";
import type { ProviderClient, SessionClient } from "../../backend/session";
import type { Session, SessionSnapshot } from "../../backend/types";
import { useToast } from "../toast";

type ChatContextValue = SessionSnapshot & {
    send: SessionClient["send"];
    stop: SessionClient["stop"];
    reset: SessionClient["reset"];
    sessionChoices: Session[] | null;
    openSessions: () => void;
    closeSessions: () => void;
    resume: (id: string) => void;
    registry: ProviderClient;
    showModels: boolean;
    openModels: () => void;
    closeModels: () => void;
    switchModel: SessionClient["switchModel"];
    contextPanel: "context" | "memory" | null;
    openContext: (page?: "context" | "memory") => void;
    closeContext: () => void;
    previewContext: SessionClient["previewContext"];
    setNotes: SessionClient["setNotes"];
    setContextLimits: SessionClient["setContextLimits"];
    compact: SessionClient["compact"];
    restoreFullContext: SessionClient["restoreFullContext"];
    sessionAction: "rename" | "export" | "import" | null;
    openSessionAction: (action: "rename" | "export" | "import") => void;
    closeSessionAction: () => void;
    rename: SessionClient["rename"];
    exportSession: SessionClient["exportSession"];
    importSession: SessionClient["importSession"];
};
export type { ChatContextValue };

const ChatContext = createContext<ChatContextValue | null>(null);

export function useChat(): ChatContextValue {
    const value = useContext(ChatContext);
    if (!value) throw new Error("useChat must be used within a ChatProvider");
    return value;
}

const message = (error: unknown) => error instanceof Error ? error.message : String(error);

/** React observes the backend's session state; the entry point owns the backend's lifetime. */
export function ChatProvider({ children, session, providers, initialSetup = false }: {
    children: ReactNode; session: SessionClient; providers: ProviderClient; initialSetup?: boolean;
}) {
    const snapshot = useSyncExternalStore(session.subscribe, session.getSnapshot);
    const [sessionChoices, setSessionChoices] = useState<Session[] | null>(null);
    const [showModels, setShowModels] = useState(initialSetup);
    const [contextPanel, setContextPanel] = useState<"context" | "memory" | null>(null);
    const [sessionAction, setSessionAction] = useState<"rename" | "export" | "import" | null>(null);
    const toast = useToast();
    const value = useMemo<ChatContextValue>(() => ({
        ...snapshot,
        send: session.send,
        stop: session.stop,
        reset: session.reset,
        registry: providers,
        showModels,
        openModels: () => { setSessionChoices(null); setContextPanel(null); setSessionAction(null); setShowModels(true); },
        closeModels: () => setShowModels(false),
        switchModel: session.switchModel,
        contextPanel,
        openContext: (page = "context") => { setContextPanel(page); setShowModels(false); setSessionChoices(null); setSessionAction(null); },
        closeContext: () => setContextPanel(null),
        previewContext: session.previewContext,
        setNotes: session.setNotes,
        setContextLimits: session.setContextLimits,
        compact: session.compact,
        restoreFullContext: session.restoreFullContext,
        sessionAction,
        openSessionAction: (action) => { setSessionAction(action); setContextPanel(null); setShowModels(false); setSessionChoices(null); },
        closeSessionAction: () => setSessionAction(null),
        rename: session.rename,
        exportSession: session.exportSession,
        importSession: session.importSession,
        sessionChoices,
        openSessions: () => {
            session.listSessions().then((sessions) => {
                setSessionChoices(sessions); setShowModels(false); setContextPanel(null); setSessionAction(null);
            }, (error) => toast.show({ message: message(error), variant: "error" }));
        },
        closeSessions: () => setSessionChoices(null),
        resume: (id) => {
            session.resume(id).then(() => setSessionChoices(null), (error) => toast.show({ message: message(error), variant: "error" }));
        },
    }), [snapshot, session, sessionChoices, toast, providers, showModels, contextPanel, sessionAction]);
    return <ChatContext.Provider value={value}>{children}</ChatContext.Provider>;
}
