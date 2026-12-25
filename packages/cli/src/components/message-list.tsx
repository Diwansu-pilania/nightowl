import { memo, useRef } from "react";
import { TextAttributes, type ScrollBoxRenderable } from "@opentui/core";
import { useKeyboard } from "@opentui/react";
import { useChat } from "../providers/chat";
import type { SessionMessage } from "../backend/types";
import { theme } from "../lib/theme";
import { AssistantText } from "./assistant-text";

/**
 * The scrollable conversation.
 *
 * `stickyScroll` + `stickyStart="bottom"` makes the scrollbox follow new
 * content as it streams in — unless the user scrolls up to read, in which
 * case it stays put until they scroll back to the bottom.
 *
 * It is not focusable: a click here must not take typing away from the input.
 */
export function MessageList({ disabled }: { disabled: boolean }) {
    const { messages, status } = useChat();
    const scroll = useRef<ScrollBoxRenderable | null>(null);
    const lastIndex = messages.length - 1;

    useKeyboard((key) => {
        const box = scroll.current;
        if (disabled || !box) return;
        const page = Math.max(1, box.viewport.height - 2);
        if (key.name === "pageup") box.scrollBy(-page);
        else if (key.name === "pagedown") box.scrollBy(page);
        else if (key.ctrl && key.name === "home") box.scrollTo(0);
        else if (key.ctrl && key.name === "end") box.scrollTo(box.scrollHeight);
        else return;
        key.preventDefault();
    });

    return (
        <scrollbox ref={scroll} focusable={false} flexGrow={1} flexBasis={0} minHeight={0} width="100%" stickyScroll stickyStart="bottom">
            <box flexDirection="column" gap={1} paddingX={2} paddingTop={1}>
                {messages.map((message, index) => (
                    <MessageItem
                        key={message.id}
                        message={message}
                        isStreaming={status === "streaming" && index === lastIndex}
                    />
                ))}
            </box>
        </scrollbox>
    );
}

type MessageItemProps = {
    message: SessionMessage;
    isStreaming: boolean;
};

// Memoised: while a reply streams, only the message being written re-renders.
const MessageItem = memo(function MessageItem({ message, isStreaming }: MessageItemProps) {
    if (message.role === "user") {
        return (
            <box border={["left"]} borderColor={theme.accent} backgroundColor={theme.panel} paddingX={1}>
                <text fg={theme.text} wrapMode="word">{message.content}</text>
            </box>
        );
    }

    return (
        <box flexDirection="column" paddingLeft={2}>
            <text fg={theme.muted} attributes={TextAttributes.DIM}>{message.model} · {message.provider}</text>
            {message.content.length > 0 && <AssistantText content={message.content} />}
            {isStreaming && message.content.length === 0 && <text fg={theme.muted}>Thinking...</text>}
            {message.error && <text fg={theme.error} wrapMode="word">{`x ${message.error}`}</text>}
            {message.interrupted && <text fg={theme.muted}>(stopped)</text>}
            {!isStreaming && !message.content && !message.error && !message.interrupted && <text fg={theme.muted}>(The model returned an empty reply.)</text>}
        </box>
    );
});
