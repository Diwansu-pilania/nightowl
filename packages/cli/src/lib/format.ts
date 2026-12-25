/** Shortens text to a terminal width, marking the cut with an ellipsis. */
export function truncate(text: string, width: number): string {
    if (Bun.stringWidth(text) <= width) return text;
    let result = "";
    for (const { segment } of new Intl.Segmenter().segment(text)) {
        if (Bun.stringWidth(result + segment) > width - 1) break;
        result += segment;
    }
    return width > 0 ? `${result}…` : "";
}

export function relativeTime(then: number, now = Date.now()): string {
    const minutes = Math.floor(Math.max(0, now - then) / 60_000);
    if (minutes < 1) return "just now";
    if (minutes < 60) return `${minutes} min ago`;
    if (minutes < 24 * 60) return `${Math.floor(minutes / 60)} h ago`;
    if (minutes < 7 * 24 * 60) return `${Math.floor(minutes / (24 * 60))} d ago`;
    return new Date(then).toLocaleDateString();
}

const NAMED: Record<string, string> = {
    amp: "&", lt: "<", gt: ">", quot: "\"", apos: "'", nbsp: " ", mdash: "—", ndash: "–", hellip: "…",
    rarr: "→", larr: "←", times: "×", deg: "°", copy: "©", bull: "•", le: "≤", ge: "≥", ne: "≠",
};
/** Decodes the HTML entities models commonly write; unknown ones stay as typed. */
export function decodeEntities(text: string): string {
    return text.replace(/&(?:#x([0-9a-f]{1,6})|#(\d{1,7})|([a-z]+));/gi, (entity, hex?: string, decimal?: string, name?: string) => {
        if (name) return NAMED[name] ?? entity;
        const code = hex ? parseInt(hex, 16) : Number(decimal);
        // Never let an entity smuggle control characters into the terminal.
        return code < 32 || (code >= 127 && code < 160) || (code >= 0xd800 && code <= 0xdfff) || code > 0x10ffff ? entity : String.fromCodePoint(code);
    });
}
