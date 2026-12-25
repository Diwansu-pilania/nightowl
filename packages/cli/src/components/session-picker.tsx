import { useState } from "react";
import { useKeyboard, useTerminalDimensions } from "@opentui/react";
import type { Session } from "../backend/types";
import { useChat } from "../providers/chat";
import { relativeTime, truncate } from "../lib/format";
import { theme } from "../lib/theme";

export function SessionPicker({ sessions }: { sessions: Session[] }) {
    const chat = useChat();
    const { width, height } = useTerminalDimensions();
    const [query, setQuery] = useState("");
    // Start on the newest conversation that isn't already open.
    const [selected, setSelected] = useState(() => Math.max(0, sessions.findIndex((session) => session.id !== chat.session.id)));
    const filtered = sessions.filter((session) => session.title.toLowerCase().includes(query.trim().toLowerCase()));
    const compact = height < 20 || width < 60;
    const pageSize = Math.max(1, Math.min(8, Math.floor((height - (compact ? 6 : 12)) / 2)));
    const pageStart = Math.floor(selected / pageSize) * pageSize;
    const inner = Math.min(74, Math.floor(width * 0.9)) - 6;
    const open = (session: Session | undefined) => { if (session) chat.resume(session.id); };
    useKeyboard((key) => {
        if (key.name === "escape") { key.preventDefault(); chat.closeSessions(); }
        if (key.name === "up") { key.preventDefault(); setSelected((i) => Math.max(0, i - 1)); }
        if (key.name === "down") { key.preventDefault(); setSelected((i) => Math.max(0, Math.min(filtered.length - 1, i + 1))); }
        if (key.name === "return" || key.name === "enter") { key.preventDefault(); open(filtered[selected]); }
    });
    return (
        <box position="absolute" top={compact ? 0 : 2} width="90%" maxWidth={74} backgroundColor={theme.panel} border padding={compact ? 0 : 1} zIndex={20}>
            <text wrapMode="none">Saved conversations</text>
            {!compact && <text fg={theme.muted} wrapMode="none">Switching saves and stops any reply in progress.</text>}
            <input focused placeholder="Type to filter…" onInput={(value) => { setQuery(value); setSelected(0); }} />
            {filtered.slice(pageStart, pageStart + pageSize).map((session, offset) => (
                <box
                    key={session.id} height={2} paddingX={1}
                    backgroundColor={selected === pageStart + offset ? theme.selected : undefined}
                    onMouseMove={() => setSelected(pageStart + offset)}
                    onMouseDown={() => open(session)}
                >
                    <text wrapMode="none">{truncate(session.title, inner)}</text>
                    <text fg={theme.muted} wrapMode="none">{`${session.id.slice(0, 8)} · ${relativeTime(session.updatedAt)}${session.id === chat.session.id ? " · open now" : ""}`}</text>
                </box>
            ))}
            {filtered.length === 0 && <text>{sessions.length ? "No matching conversations." : "No saved conversations yet."}</text>}
            <text fg={theme.muted} wrapMode="none">{`${filtered.length ? selected + 1 : 0}/${filtered.length}${compact ? "" : " · ↑/↓ select"} · Enter resume · Esc close`}</text>
        </box>
    );
}
