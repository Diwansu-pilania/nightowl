import { useEffect, useState } from "react";
import { useTerminalDimensions } from "@opentui/react";
import { useChat } from "../providers/chat";
import { truncate } from "../lib/format";
import { theme } from "../lib/theme";

const FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/** Spinner and elapsed seconds; its timer only exists while a reply streams. */
function Working({ compact }: { compact: boolean }) {
    const [started] = useState(Date.now);
    const [tick, setTick] = useState(0);
    useEffect(() => {
        const timer = setInterval(() => setTick((value) => value + 1), 120);
        return () => clearInterval(timer);
    }, []);
    return <text flexShrink={0} fg={theme.accent}>{`${FRAMES[tick % FRAMES.length]} ${Math.floor((Date.now() - started) / 1000)}s`}<span fg={theme.muted}>{compact ? " · esc" : " · esc to stop"}</span></text>;
}

export function StatusBar() {
    const { config, status, session, lastContext, budget } = useChat();
    const { width } = useTerminalDimensions();
    const room = Math.max(10, width - 14);
    const model = truncate(config.model, Math.floor(room * 0.4));
    // How full the last request was, for the model it was sent to.
    const used = lastContext && budget && budget.inputBudget > 0 && lastContext.model === config.model && lastContext.provider === config.provider
        ? `${Math.min(100, Math.round(100 * lastContext.estimatedTokens / budget.inputBudget))}% context` : "";
    const showDetails = width >= 60;
    const title = truncate(session.title, Math.max(8, Math.floor(room * 0.25)));

    return (
        <box flexDirection="row" justifyContent="space-between" width="100%" height={1} overflow="hidden">
            <text wrapMode="none" flexShrink={1}><span fg={theme.accent}>Chat</span><span fg={theme.muted}> › </span>{model}<span fg={theme.muted}>{` ${config.provider}`}</span></text>
            {status === "streaming" ? <Working compact={width < 50} />
                : showDetails && <text wrapMode="none" flexShrink={0} fg={theme.muted}>{[used, title].filter(Boolean).join(" · ")}</text>}
        </box>
    );
}
