import { memo, useMemo, type ReactNode } from "react";
import { TextAttributes } from "@opentui/core";
import { useTerminalDimensions } from "@opentui/react";
import { marked, type Token, type Tokens } from "marked";
import { decodeEntities } from "../lib/format";
import { theme } from "../lib/theme";

// Basic Markdown without network-loaded parsers, syntax workers, HTML execution,
// or image fetching. Source text remains unchanged in the saved transcript.
const isBreak = (token: Token) => token.type === "br" || (token.type === "html" && /^<br\s*\/?>$/i.test(token.raw.trim()));
const children = (token: Token): Token[] | undefined => "tokens" in token && Array.isArray(token.tokens) ? token.tokens : undefined;
const literal = (token: Token) => decodeEntities("text" in token && typeof token.text === "string" ? token.text : token.raw);

/** Plain text, for table cells that must be measured. */
function flatten(tokens: Token[] = []): string {
    return tokens.map((token) => {
        if (isBreak(token)) return " ";
        if (token.type === "checkbox") return "";
        if (token.type === "codespan") return token.text;
        if (token.type === "link" && token.text !== token.href) return `${flatten(token.tokens)} (${token.href})`;
        const nested = children(token);
        return nested ? flatten(nested) : literal(token);
    }).join("");
}

function inline(tokens: Token[] = []): ReactNode[] {
    return tokens.map((token, key) => {
        if (isBreak(token)) return "\n";
        switch (token.type) {
            case "checkbox": return null; // Drawn next to the list marker.
            // Code is literal: an entity written inside it is part of the code.
            case "codespan": return <span key={key} fg={theme.code}>{token.text}</span>;
            case "strong": return <strong key={key}>{inline(token.tokens)}</strong>;
            case "em": return <em key={key}>{inline(token.tokens)}</em>;
            case "del": return <span key={key} attributes={TextAttributes.STRIKETHROUGH}>{inline(token.tokens)}</span>;
            case "link": return token.text === token.href
                ? <u key={key}>{token.href}</u>
                : <span key={key}><u>{inline(token.tokens)}</u><span fg={theme.muted}>{` (${token.href})`}</span></span>;
            case "image": return `[Image: ${token.text}] (${token.href})`;
        }
        const nested = children(token);
        return nested ? <span key={key}>{inline(nested)}</span> : literal(token);
    });
}

function Table({ table }: { table: Tokens.Table }) {
    const { width } = useTerminalDimensions();
    const header = table.header.map((cell) => flatten(cell.tokens));
    const rows = table.rows.map((row) => row.map((cell) => flatten(cell.tokens)));
    const widths = header.map((title, column) => Math.max(...[title, ...rows.map((row) => row[column] ?? "")].map((cell) => Bun.stringWidth(cell))));
    // Too wide to align: one "header: value" line per cell keeps every value readable.
    if (widths.reduce((sum, value) => sum + value + 3, 0) > width - 8) {
        return <box gap={1}>
            {rows.map((row, index) => <box key={index}>
                {row.map((cell, column) => <text key={column} fg={theme.text} wrapMode="word"><strong>{`${header[column]}: `}</strong>{cell}</text>)}
            </box>)}
        </box>;
    }
    const line = (row: string[]) => widths.map((size, column) => {
        const cell = row[column] ?? "";
        const space = " ".repeat(size - Bun.stringWidth(cell));
        return table.align[column] === "right" ? space + cell : cell + space;
    }).join(" │ ").trimEnd();
    return <box>
        <text fg={theme.text} attributes={TextAttributes.BOLD} wrapMode="none">{line(header)}</text>
        <text fg={theme.muted} wrapMode="none">{widths.map((size) => "─".repeat(size)).join("─┼─")}</text>
        {rows.map((row, index) => <text key={index} fg={theme.text} wrapMode="none">{line(row)}</text>)}
    </box>;
}

function List({ list }: { list: Tokens.List }) {
    return <box gap={list.loose ? 1 : 0}>
        {list.items.map((item, index) => <box key={index} flexDirection="row">
            <text flexShrink={0} fg={theme.muted}>{`${list.ordered ? `${Number(list.start) + index}.` : "•"} ${item.task ? item.checked ? "[x] " : "[ ] " : ""}`}</text>
            <box flexGrow={1} flexShrink={1} flexBasis={0}><Blocks tokens={item.tokens.filter((token) => token.type !== "checkbox")} /></box>
        </box>)}
    </box>;
}

function block(token: Token, key: number): ReactNode {
    switch (token.type) {
        case "code": return <box key={key} backgroundColor={theme.panel} paddingX={1}>
            {token.lang && <text fg={theme.muted}>{token.lang}</text>}
            <text fg={theme.text} wrapMode="word">{token.text}</text>
        </box>;
        case "heading": return <text key={key} fg={theme.accent} attributes={TextAttributes.BOLD} wrapMode="word">{inline(token.tokens)}</text>;
        case "list": return <List key={key} list={token as Tokens.List} />;
        case "blockquote": return <box key={key} border={["left"]} borderColor={theme.muted} paddingLeft={1}><Blocks tokens={token.tokens ?? []} gap={1} /></box>;
        case "table": return <Table key={key} table={token as Tokens.Table} />;
        case "hr": return <text key={key} fg={theme.muted}>────────────────────</text>;
        default: return <text key={key} fg={theme.text} wrapMode="word">{inline(children(token) ?? [token])}</text>;
    }
}

function Blocks({ tokens, gap = 0 }: { tokens: Token[]; gap?: number }) {
    return <box gap={gap}>{tokens.filter((token) => token.type !== "space").map(block)}</box>;
}

export const AssistantText = memo(function AssistantText({ content }: { content: string }) {
    const tokens = useMemo(() => marked.lexer(content, { gfm: true }), [content]);
    return <Blocks tokens={tokens} gap={1} />;
});
