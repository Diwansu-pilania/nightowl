import { expect, test } from "bun:test";
import { decodeEntities, relativeTime, truncate } from "./format";

test("truncate respects display width", () => {
    expect(truncate("short", 10)).toBe("short");
    expect(truncate("vendor/long-model", 8)).toBe("vendor/…");
    expect(Bun.stringWidth(truncate("日本語テキスト", 6))).toBeLessThanOrEqual(6);
});
test("relativeTime uses compact units", () => {
    expect(relativeTime(0, 30_000)).toBe("just now");
    expect(relativeTime(0, 5 * 60_000)).toBe("5 min ago");
    expect(relativeTime(0, 3 * 3_600_000)).toBe("3 h ago");
    expect(relativeTime(0, 2 * 86_400_000)).toBe("2 d ago");
});
test("decodeEntities handles named and numeric forms but not control characters", () => {
    expect(decodeEntities("a &lt; b &amp;&amp; it&#39;s &#x27;ok&#x27; &mdash; &unknown;")).toBe("a < b && it's 'ok' — &unknown;");
    expect(decodeEntities("&#27;[31m &#x1b;")).toBe("&#27;[31m &#x1b;");
});
