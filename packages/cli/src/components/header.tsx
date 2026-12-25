import { useTerminalDimensions } from "@opentui/react";
import { theme } from "../lib/theme";

export function Header() {
    const { width, height } = useTerminalDimensions();
    const hints = <text fg={theme.muted} wrapMode="none">{width < 60 ? "/ for commands" : "Enter send · Ctrl+J new line · / commands · /sessions to resume"}</text>;
    // The large logo needs about 51 columns; a clipped one is unreadable.
    if (width < 56 || height < 18) {
        return <box alignItems="center" flexShrink={0}><text fg={theme.accent}><strong>NIGHTOWL</strong></text>{hints}</box>;
    }
    return (
        <box alignItems="center" gap={1} flexShrink={0}>
            <box flexDirection="row" alignItems="center" justifyContent="center" gap={0.5}>
                <ascii-font font="slick" text="NIGHT" color="gray" />
                <ascii-font font="slick" text="OWL" />
            </box>
            {hints}
        </box>
    );
}
