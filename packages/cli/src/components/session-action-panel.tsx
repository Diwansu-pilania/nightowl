import { useEffect, useRef, useState } from "react";
import { useKeyboard } from "@opentui/react";
import type { InputRenderable } from "@opentui/core";
import { useChat } from "../providers/chat";
import { useToast } from "../providers/toast";
import { runSessionAction } from "../lib/session-actions";
import { theme } from "../lib/theme";

export function SessionActionPanel({ action }: { action: "rename" | "export" | "import" }) {
    const chat = useChat();
    const toast = useToast();
    const input = useRef<InputRenderable | null>(null);
    const [value, setValue] = useState(action === "rename" ? chat.session.title : action === "export" ? `nightowl-${chat.session.id.slice(0, 8)}.nightowl.json` : "");
    const [error, setError] = useState("");
    const [busy, setBusy] = useState(false);
    // A ref, not state: two quick Enters arrive before React re-renders.
    const pending = useRef(false);
    const mounted = useRef(true);
    useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
    const submit = async () => {
        if (pending.current) return;
        pending.current = true; setBusy(true); setError("");
        try {
            const message = await runSessionAction(chat, action, input.current?.value ?? value);
            toast.show({ message, variant: "success" });
            if (mounted.current) chat.closeSessionAction();
        } catch (failure) {
            const message = failure instanceof Error ? failure.message : String(failure);
            if (mounted.current) setError(message);
            else toast.show({ message, variant: "error" });
        } finally {
            pending.current = false;
            if (mounted.current) setBusy(false);
        }
    };
    useKeyboard((key) => {
        if (key.name === "escape") { key.preventDefault(); chat.closeSessionAction(); }
        if (key.name === "return" || key.name === "enter") { key.preventDefault(); void submit(); }
    });
    return <box position="absolute" top={1} width="94%" maxWidth={90} border paddingX={1} backgroundColor={theme.panel} zIndex={20}>
        <text>{action === "rename" ? "Rename conversation" : action === "export" ? "Export conversation" : "Import conversation"}</text>
        <text fg={theme.muted} wrapMode="word">{action === "rename" ? "Title (up to 70 characters)" : action === "export"
            ? "New JSON file path. Contains chat text and task notes; existing files are never overwritten."
            : "Session JSON file path. Creates a new conversation here, with its notes. No model request starts automatically."}</text>
        <input ref={input} value={value} onInput={setValue} focused />
        {error && <text fg={theme.error} wrapMode="word">{error}</text>}
        <text fg={theme.muted}>{busy ? "Working…" : "Enter apply · Esc cancel"}</text>
    </box>;
}
