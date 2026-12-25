import { afterEach, describe, expect, test } from "bun:test";
import { testRender } from "@opentui/react/test-utils";
import { act } from "react";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { Root } from "./app";
import { Backend } from "./backend/process";
import { SessionClient } from "./backend/session";
import { selectionKey } from "./backend/types";
import { startMockProvider, type Script } from "./test/mock-provider";

/**
 * End-to-end UI tests: render the real app into a virtual 100x30 terminal,
 * drive it with simulated key presses, and assert on the characters drawn.
 * Each test runs the real Rust backend (debug build) with an isolated data
 * directory, talking to a local mock provider: no network or API key needed.
 */

const EXE = process.platform === "win32" ? ".exe" : "";
const BACKEND = process.env.NIGHTOWL_BACKEND ?? resolve(import.meta.dir, "..", "..", "..", "backend", "target", "debug", `nightowl-backend${EXE}`);
const config = { provider: "ollama" as const, model: "mock-model" };

let destroy: (() => Promise<void>) | null = null;
afterEach(async () => {
    await act(async () => {
        await destroy?.();
        await Bun.sleep(10);
    });
    destroy = null;
});

type AppOptions = { replies?: Record<string, Script>; tags?: string[]; cloudModels?: { id: string; name?: string }[]; env?: Record<string, string>; initialSetup?: boolean };
const reply = (chunks: string[], delayMs?: number): Record<string, Script> => ({ default: { chunks, delayMs } });

async function renderApp(options: AppOptions = {}) {
    if (!existsSync(BACKEND)) throw new Error(`Build the backend first: cargo build --manifest-path backend/Cargo.toml (missing ${BACKEND})`);
    const provider = startMockProvider(options);
    const prefix = join(tmpdir(), "nightowl-ui-");
    const dataDir = mkdtempSync(prefix);
    const env = {
        ...process.env, NIGHTOWL_DATA_DIR: dataDir, NIGHTOWL_PROVIDER: "ollama", NIGHTOWL_MODEL: "mock-model",
        OLLAMA_BASE_URL: provider.origin, OPENROUTER_API_KEY: "", NIGHTOWL_TEST_OPENROUTER_BASE_URL: `${provider.origin}/cloud`,
        ...options.env,
    };
    const backend = Backend.start({ path: BACKEND, cwd: dataDir, env });
    const { session, providers } = await SessionClient.open(backend, { cwd: dataDir });
    const setup = await testRender(
        <Root session={session} providers={providers} initialSetup={options.initialSetup} />,
        { width: 100, height: 30 },
    );
    let closed = false;
    const close = async () => {
        if (closed) return;
        closed = true;
        setup.renderer.destroy();
        await backend.close();
    };
    destroy = async () => {
        await close();
        provider.stop();
        const target = resolve(dataDir);
        if (!target.startsWith(resolve(prefix)) || target === resolve(tmpdir())) throw new Error("Unsafe test cleanup path");
        rmSync(target, { recursive: true, force: true });
    };
    await setup.renderOnce();

    // The test renderer has no render loop: it only draws when we call
    // renderOnce(). `act()` tells React to apply pending state updates first.
    // OpenTUI parses key presses asynchronously, so we keep act() open a few
    // milliseconds after sending them; otherwise the resulting React updates
    // land outside act() and React prints warnings.
    const type = async (text: string) => {
        await act(async () => {
            await setup.mockInput.typeText(text);
            await Bun.sleep(10);
        });
    };
    const press = async (key: "enter" | "escape") => {
        await act(async () => {
            if (key === "enter") setup.mockInput.pressEnter();
            else setup.mockInput.pressEscape();
            await Bun.sleep(10);
        });
    };

    /** Keeps letting time pass and re-rendering until the screen matches. */
    const waitForScreen = async (predicate: (frame: string) => boolean, timeoutMs = 4000) => {
        const deadline = Date.now() + timeoutMs;
        for (;;) {
            await act(() => Bun.sleep(10));
            await setup.renderOnce();
            const frame = setup.captureCharFrame();
            if (predicate(frame)) return frame;
            if (Date.now() > deadline) {
                throw new Error(`Timed out waiting for the screen. Last frame:\n${frame}`);
            }
        }
    };

    return { ...setup, backend, session, providers, provider, dataDir, env, close, type, press, waitForScreen };
}

const prompt = (app: { provider: { calls: { messages: unknown }[] } }, index: number) => JSON.stringify(app.provider.calls[index]?.messages);

describe("context and task memory", () => {
    test("/memory saves notes without sending a chat request, and Esc cancels edits", async () => {
        const app = await renderApp({ replies: reply(["notes received"]) });
        await app.type("/memory"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("Task memory"));
        await app.type("Project Sparrow. Never use cloud sync.");
        await act(async () => { app.mockInput.pressKey("s", { ctrl: true }); await Bun.sleep(20); });
        await app.waitForScreen((frame) => frame.includes("Task notes saved"));
        expect(app.session.getSnapshot().contextState.notes).toBe("Project Sparrow. Never use cloud sync.");
        expect(app.provider.calls).toHaveLength(0);
        await app.type("/memory"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("Never use cloud sync"));
        await app.type("UNSAVED CHANGE"); await app.press("escape");
        await app.waitForScreen((frame) => !frame.includes("Task memory"));
        expect(app.session.getSnapshot().contextState.notes).not.toContain("UNSAVED");
        await app.type("Continue"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("notes received"));
        expect(prompt(app, 0)).toContain("Never use cloud sync");
    });

    test("/context changes window and reply limits for the selected model", async () => {
        const app = await renderApp({ replies: reply(["bounded answer"]) });
        await app.type("/context"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("Context inspector"));
        await app.type("b");
        await app.waitForScreen((frame) => frame.includes("Total context window"));
        await act(async () => {
            app.mockInput.pressKey("END");
            await app.mockInput.pressKeys(["BACKSPACE", "BACKSPACE", "BACKSPACE", "BACKSPACE"]);
            await Bun.sleep(10);
        });
        await app.type("2048"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("Maximum reply tokens"));
        await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("Window 2,048"));
        expect(app.session.getSnapshot().contextState.overrides[selectionKey(config)]).toEqual({ contextWindow: 2048, maxOutputTokens: 512 });
        await app.press("escape");
        await app.waitForScreen((frame) => !frame.includes("Context inspector"));
        await app.type("Use the limits"); await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("bounded answer"));
        expect(app.provider.calls[0]?.max_tokens).toBe(512);
    });

    test("/compact shows source evidence and preserves the transcript without an extra request", async () => {
        const app = await renderApp({ replies: reply(["Saved answer. ".repeat(35)]) });
        for (let i = 0; i < 3; i++) {
            await app.type(`Remember requirement ${i}`); await app.press("enter");
            await app.waitForScreen(() => app.session.getSnapshot().status === "idle" && app.session.getSnapshot().messages.length === 2 * (i + 1));
        }
        await app.type("/compact"); await app.press("enter");
        const frame = await app.waitForScreen((f) => f.includes("Context inspector") && f.includes("older sources: 2"));
        expect(frame).toContain("conservative UTF-8");
        expect(app.provider.calls).toHaveLength(3);
        expect(app.session.getSnapshot().messages).toHaveLength(6);
        expect(app.session.getSnapshot().lastContext?.summary).toContain("Remember requirement 0");
        await app.type("r");
        await app.waitForScreen(() => !app.session.getSnapshot().contextState.forceCompact);
    });

    test("oversized messages stay in the editor with an actionable error", async () => {
        const app = await renderApp({ replies: reply(["should not run"]) });
        await act(async () => { await app.mockInput.pasteBracketedText("Keep this input " + "x".repeat(5000)); await Bun.sleep(20); });
        await app.press("enter");
        await app.waitForScreen((frame) => frame.replace(/\s+/g, " ").includes("Nothing was sent"));
        expect(app.provider.calls).toHaveLength(0);
        expect(app.session.getSnapshot().messages).toHaveLength(0);
        await act(async () => { await app.session.setContextLimits({ contextWindow: 16000, maxOutputTokens: 2048 }); });
        await app.press("enter");
        await app.waitForScreen((frame) => frame.includes("should not run"));
        expect(app.session.getSnapshot().messages[0]?.content).toStartWith("Keep this input");
    });

    test("long replies leave the input visible and can be previewed and compacted", async () => {
        const app = await renderApp({ replies: reply(["Long completed reply. ".repeat(300)]) });
        await app.type("Give a long answer"); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().messages[1]?.status === "completed");
        const frame = app.captureCharFrame();
        expect(frame).toContain("Ask anything");
        expect(frame).toContain("Chat");
        await app.type("/compact"); await app.press("enter");
        const preview = await app.waitForScreen((screen) => screen.includes("Context inspector"));
        expect(preview).not.toContain("Nothing was sent");
        expect(app.session.getSnapshot().lastContext?.compacted).toBe(true);
    });
});

describe("chat", () => {
    test("exports and imports through dialogs, preserving notes and context for the next reply", async () => {
        const app = await renderApp({ replies: reply(["Saved Sparrow reply"]) });
        const file = join(app.dataDir, "portable chat.nightowl.json");
        await act(async () => { await app.session.setNotes("Keep SQLite"); });
        await app.type("Remember Sparrow"); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().messages[1]?.status === "completed");
        const original = app.session.getSnapshot().session.id;
        await app.type("/export"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Export conversation"));
        const defaultName = `nightowl-${original.slice(0, 8)}.nightowl.json`;
        await act(async () => { app.mockInput.pressKey("END"); await app.mockInput.pressKeys(Array(defaultName.length).fill("BACKSPACE")); await Bun.sleep(10); });
        await app.type(file); await app.press("enter");
        await app.waitForScreen((f) => !f.includes("Export conversation"));
        expect(JSON.parse(readFileSync(file, "utf8")).notes).toBe("Keep SQLite");
        await app.type("/import"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Import conversation"));
        await app.type(file); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().session.id !== original);
        expect(app.session.getSnapshot().messages).toHaveLength(2);
        expect(app.session.getSnapshot().contextState.notes).toBe("Keep SQLite");
        expect(app.session.config).toMatchObject(config);
        expect(app.provider.calls).toHaveLength(1);
        await app.type("Continue"); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().messages[3]?.status === "completed");
        expect(app.provider.calls).toHaveLength(2);
        expect(prompt(app, 1)).toContain("Remember Sparrow");
        expect(prompt(app, 1)).toContain("Keep SQLite");
    });

    test("renders basic Markdown and code without changing the saved answer", async () => {
        const content = "## Implementation\n\nUse **TypeScript** and `SQLite`.\n\n- Keep context\n- Save sessions\n\n```ts\nconst answer = 42;\n```";
        const app = await renderApp({ replies: reply([content]) });
        await app.type("Explain"); await app.press("enter");
        const frame = await app.waitForScreen((f) => f.includes("const answer = 42;"));
        expect(frame).toContain("Implementation");
        expect(frame).not.toContain("## Implementation");
        expect(frame).not.toContain("**TypeScript**");
        expect(app.session.getSnapshot().messages[1]?.content).toBe(content);
    });

    test("renders nested lists, entities, quotes and aligned tables", async () => {
        const content = "- one &amp; two\n  - nested `&amp;`\n- [x] done\n\n1. first\n\n   ```rust\n   fn main() {}\n   ```\n2. second\n\n> quoted **text**\n\n| Name | Count |\n|---|---:|\n| alpha | 1 |\n| beta long | 200 |";
        const app = await renderApp({ replies: reply([content]) });
        await app.type("Explain"); await app.press("enter");
        const frame = await app.waitForScreen((f) => f.includes("beta long"));
        expect(frame).toMatch(/• one & two *\n +• nested &amp; *\n +• \[x\] done/);
        expect(frame).toMatch(/1\. first *\n +rust *\n +fn main\(\) \{\} *\n *\n +2\. second/);
        expect(frame).toContain("│ quoted text");
        expect(frame).toContain("alpha     │     1");
        expect(frame).toContain("beta long │   200");
    });

    test("renames a session through its dialog without sending a model request", async () => {
        const app = await renderApp();
        await app.type("/rename"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Rename conversation"));
        await act(async () => { app.mockInput.pressKey("END"); await app.mockInput.pressKeys(Array(16).fill("BACKSPACE")); await Bun.sleep(10); });
        await app.type("Sparrow plan"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Conversation renamed"));
        expect(app.session.getSnapshot().session.title).toBe("Sparrow plan");
        expect(app.provider.calls).toHaveLength(0);
        await app.type("First message"); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().messages[1]?.status === "completed");
        expect(app.session.getSnapshot().session.title).toBe("Sparrow plan");
    });

    test("uses wide terminals and reflows on resize without losing the draft", async () => {
        const text = "This answer uses the available terminal width instead of wrapping inside a narrow centered column with large empty margins.";
        const app = await renderApp({ replies: reply([text]) });
        await act(async () => { app.resize(180, 32); await Bun.sleep(10); });
        await app.type("Show a wide reply"); await app.press("enter");
        const wide = await app.waitForScreen((frame) => frame.includes(text));
        const input = wide.split("\n").find((line) => line.includes("Ask anything"))!;
        expect(input.indexOf("│")).toBeLessThan(6);
        expect(input.lastIndexOf("│")).toBeGreaterThan(170);
        await app.type("Draft survives resizing");
        await act(async () => { app.resize(80, 24); await Bun.sleep(10); });
        const narrow = await app.waitForScreen((frame) => frame.includes("Draft survives resizing"));
        expect(narrow).toContain("mock-model");
        expect(app.session.getSnapshot().messages[1]?.content).toBe(text);
    });

    test("starts on the home screen with the model in the status bar", async () => {
        const { captureCharFrame } = await renderApp();
        const frame = captureCharFrame();

        expect(frame).toContain("Ask anything");
        expect(frame).toContain("mock-model");
    });

    test("sends a message and streams the reply", async () => {
        const app = await renderApp({ replies: reply(["Hello ", "from ", "NightOwl!"]) });

        await app.type("hi there");
        await app.press("enter");

        const frame = await app.waitForScreen((f) => f.includes("Hello from NightOwl!"));
        expect(frame).toContain("hi there"); // the user's own message is shown too
    });

    test("Esc stops a reply that is still streaming", async () => {
        const chunks = Array.from({ length: 40 }, (_, i) => `w${i} `);
        const app = await renderApp({ replies: reply(chunks, 30) });

        await app.type("write a lot");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("w1 "));

        await app.press("escape");

        const frame = await app.waitForScreen((f) => f.includes("(stopped)"));
        expect(frame).not.toContain("w39");
    });

    test("/new clears the conversation", async () => {
        const app = await renderApp({ replies: reply(["first reply"]) });

        await app.type("hello");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("first reply"));

        await app.type("/new");
        await app.press("enter");

        const frame = await app.waitForScreen((f) => f.includes("Started a new conversation"));
        expect(frame).not.toContain("first reply");
        expect(frame).toContain("Ask anything");
    });

    test("shows a config problem instead of calling the model", async () => {
        const app = await renderApp({ replies: reply(["should not be used"]), env: { NIGHTOWL_PROVIDER: "openrouter" } });

        await app.type("hi");
        await app.press("enter");

        await app.waitForScreen((f) => f.includes("OPENROUTER_API_KEY is not set"));
        expect(app.provider.calls).toHaveLength(0);
    });

    test("/sessions restores the conversation kept by /new", async () => {
        const app = await renderApp({ replies: reply(["Remember the old task"]) });
        await app.type("first project task");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("Remember the old task"));
        const originalId = app.session.getSnapshot().session.id;
        await app.type("/new");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("Started a new conversation"));
        await app.type("/sessions");
        await app.press("enter");
        const menu = await app.waitForScreen((f) => f.includes("Saved conversations"));
        expect(menu).toContain("first project task");
        await act(async () => { app.mockInput.pressArrow("down"); await Bun.sleep(10); });
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("Remember the old task") && !f.includes("Saved conversations"));
        expect(app.session.getSnapshot().session.id).toBe(originalId);
    });

    test("a command submitted before the menu renders never goes to the model", async () => {
        const app = await renderApp({ replies: reply(["this should never run"]) });
        const originalId = app.session.getSnapshot().session.id;
        await act(async () => {
            await app.mockInput.typeText("/new");
            app.mockInput.pressEnter();
            await Bun.sleep(10);
        });
        await app.waitForScreen((f) => f.includes("Started a new conversation"));
        expect(app.session.getSnapshot().session.id).not.toBe(originalId);
        expect(app.provider.calls).toHaveLength(0);
    });

    test("/models searches local models and continues the same conversation", async () => {
        const app = await renderApp({
            tags: ["local-one", "local-two"],
            replies: { "mock-model": { chunks: ["Original reply"] }, "local-two": { chunks: ["Reply from the new model"] } },
        });
        await app.type("Keep the GraphQL requirement"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Original reply"));
        const sessionId = app.session.getSnapshot().session.id;
        await app.type("/models"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Models & providers"));
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("local-two"));
        await app.type("local-two"); await app.press("enter");
        await app.waitForScreen((f) => !f.includes("Models & providers") && f.includes("local-two"));
        expect(app.session.config.model).toBe("local-two");
        expect(app.session.getSnapshot().session.id).toBe(sessionId);
        await app.type("Continue the task"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Reply from the new model"));
        expect(app.provider.calls[1]?.model).toBe("local-two");
        expect(prompt(app, 1)).toContain("Keep the GraphQL requirement");
    });

    test("setup masks API keys and keeps them out of chat history and storage", async () => {
        const app = await renderApp({ initialSetup: true, cloudModels: [{ id: "vendor/chat-model", name: "Chat" }] });
        await act(async () => { app.mockInput.pressArrow("down"); await Bun.sleep(10); });
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("API key (hidden)"));
        await app.type("synthetic-ui-key");
        const secretFrame = await app.waitForScreen((f) => f.includes("characters"));
        expect(secretFrame).not.toContain("synthetic-ui-key");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("vendor/chat-model"));
        await app.press("enter");
        await app.waitForScreen((f) => !f.includes("Models & providers") && f.includes("vendor/chat-model"));
        expect(app.session.config.provider).toBe("openrouter");
        expect(JSON.stringify(app.session.getSnapshot())).not.toContain("synthetic-ui-key");
        expect(app.session.getSnapshot().messages).toHaveLength(0);
        expect(existsSync(join(app.dataDir, "credentials.json"))).toBe(false);
        expect(readFileSync(join(app.dataDir, "settings.json"), "utf8")).not.toContain("synthetic-ui-key");
        expect(app.provider.requests.find((r) => r.path === "/cloud/key")?.authorization).toBe("Bearer synthetic-ui-key");
        expect(app.provider.calls).toHaveLength(0);
    });

    test("the picker handles Esc and asks before stopping an active response", async () => {
        const app = await renderApp({ tags: ["replacement"], replies: reply(Array.from({ length: 200 }, () => "stream "), 20) });
        await app.type("write a long response"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("stream "));
        await app.type("/models"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Models & providers"));
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("replacement"));
        await app.press("escape");
        // Wait for the standalone Escape to be parsed before sending Enter;
        // adjacent ESC + Enter bytes otherwise represent Alt+Enter in a terminal.
        await app.waitForScreen((f) => f.includes("Choose where to run"));
        expect(app.session.getSnapshot().status).toBe("streaming");
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("replacement"));
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("Stop the current reply"));
        expect(app.session.config.model).toBe("mock-model");
        await app.press("enter");
        await app.waitForScreen((f) => !f.includes("Models & providers") && f.includes("(stopped)"));
        expect(app.session.config.model).toBe("replacement");
        expect(app.session.getSnapshot().status).toBe("idle");
        expect(app.session.getSnapshot().messages).toHaveLength(2);
    });

    test("closing the UI saves a partial reply that the next launch resumes", async () => {
        const app = await renderApp({ replies: reply(Array.from({ length: 100 }, (_, i) => `part${i} `), 20) });
        await app.type("long task"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("part2 "));
        const id = app.session.getSnapshot().session.id;
        const visible = app.session.getSnapshot().messages[1]!.content;
        await act(async () => { await app.close(); });
        const reopened = Backend.start({ path: BACKEND, cwd: app.dataDir, env: app.env });
        try {
            const { session } = await SessionClient.open(reopened, { cwd: app.dataDir });
            const saved = session.getSnapshot().messages[1]!;
            expect(session.getSnapshot().session.id).toBe(id);
            expect(saved.status).toBe("interrupted");
            expect(saved.content.startsWith(visible)).toBe(true);
        } finally {
            await reopened.close();
        }
    });
});

describe("interaction", () => {
    const key = (app: Awaited<ReturnType<typeof renderApp>>, name: string, ctrl = false) =>
        act(async () => { app.mockInput.pressKey(name, { ctrl }); await Bun.sleep(20); });

    test("clicking the conversation or a panel's background keeps typing where it belongs", async () => {
        const app = await renderApp({ replies: reply(["clickable reply"]) });
        await app.type("hello"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("clickable reply"));
        await act(async () => { await app.mockMouse.click(10, 3); await Bun.sleep(20); });
        await app.type("still typing");
        const frame = await app.waitForScreen((f) => f.includes("still typing"));
        const row = frame.split("\n").findIndex((line) => line.includes("still typing"));
        await key(app, "u", true);
        await app.type("/rename"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Rename conversation"));
        await act(async () => { await app.mockMouse.click(10, row); await Bun.sleep(20); });
        await app.type(" ZZ");
        await app.waitForScreen((f) => f.includes("hello ZZ"));
    });

    test("a model ID can be entered by hand with Ctrl+O", async () => {
        const app = await renderApp({ tags: [] });
        await app.type("/models"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Models & providers"));
        await app.press("enter");
        await app.waitForScreen((f) => f.includes("No models listed"));
        await key(app, "o", true);
        await app.waitForScreen((f) => f.includes("Model ID"));
        await app.type("typed-model"); await app.press("enter");
        await app.waitForScreen((f) => !f.includes("Models & providers") && f.includes("typed-model"));
        expect(app.session.config.model).toBe("typed-model");
    });

    test("pressing Enter twice imports once", async () => {
        const app = await renderApp({ replies: reply(["answer"]) });
        await app.type("original"); await app.press("enter");
        await app.waitForScreen(() => app.session.getSnapshot().messages[1]?.status === "completed");
        const file = join(app.dataDir, "chat.nightowl.json");
        await act(() => app.session.exportSession(file));
        await app.type("/import"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Import conversation"));
        await app.type(file);
        await act(async () => { app.mockInput.pressEnter(); app.mockInput.pressEnter(); await Bun.sleep(20); });
        await app.waitForScreen((f) => f.includes("Imported into a new conversation"));
        await act(() => Bun.sleep(100));
        expect(await app.session.listSessions()).toHaveLength(2);
    });

    test("commands take arguments and are never sent to the model", async () => {
        const app = await renderApp();
        await app.type("/rename Sparrow plan"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Conversation renamed"));
        expect(app.session.getSnapshot().session.title).toBe("Sparrow plan");
        await app.type("/new please"); await app.press("enter");
        const frame = await app.waitForScreen((f) => f.includes("doesn't take any text"));
        expect(frame).toContain("/new please");
        expect(app.provider.calls).toHaveLength(0);
    });

    test("the command menu is drawn over the conversation", async () => {
        const app = await renderApp({ replies: reply([Array.from({ length: 60 }, (_, i) => `- line-${i}-end`).join("\n")]) });
        await app.type("list"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("line-59-end"));
        await app.type("/");
        const frame = await app.waitForScreen((f) => f.includes("/new "));
        for (const text of ["/models     Switch provider or model", "/sessions   Browse saved conversations", "/copy       Copy the last reply"]) expect(frame).toContain(text);
    });

    test("PageUp and PageDown scroll the conversation from the input", async () => {
        const app = await renderApp({ replies: reply([Array.from({ length: 80 }, (_, i) => `- line-${i}-end`).join("\n")]) });
        await app.type("list"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("line-79-end"));
        await key(app, "\x1b[5~");
        await app.waitForScreen((f) => !f.includes("line-79-end"));
        await key(app, "\x1b[6~");
        await app.waitForScreen((f) => f.includes("line-79-end"));
    });

    test("cut-off replies are marked failed and limited replies explain why", async () => {
        const app = await renderApp({ replies: { default: { chunks: ["half an ans"], cut: true } } });
        await app.type("go"); await app.press("enter");
        const frame = await app.waitForScreen((f) => f.includes("closed before the reply finished"));
        expect(frame).toContain("half an ans");
        expect(app.session.getSnapshot().messages[1]?.status).toBe("failed");
        await app.close();
        await destroy?.();
        const limited = await renderApp({ replies: { default: { chunks: ["long"], finishReason: "length" } } });
        await limited.type("go"); await limited.press("enter");
        await limited.waitForScreen((f) => f.includes("reached its token limit"));
        expect(limited.session.getSnapshot().messages[1]?.status).toBe("interrupted");
    });

    test("notes written during a reply can be saved by stopping it", async () => {
        const app = await renderApp({ replies: reply(Array.from({ length: 200 }, () => "stream "), 20) });
        await app.type("go"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("stream "));
        await app.type("/memory"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("Task memory"));
        await app.type("Keep this note");
        await key(app, "s", true);
        await app.waitForScreen((f) => f.includes("Press Ctrl+S again"));
        expect(app.session.getSnapshot().status).toBe("streaming");
        await key(app, "s", true);
        await app.waitForScreen((f) => f.includes("Task notes saved"));
        expect(app.session.getSnapshot().contextState.notes).toBe("Keep this note");
    });

    test("a stopped backend is reported instead of failing silently", async () => {
        const app = await renderApp();
        await act(async () => { await app.backend.close(); await Bun.sleep(20); });
        await app.waitForScreen((f) => f.includes("backend stopped"));
        await app.type("/new"); await app.press("enter");
        await app.waitForScreen((f) => f.includes("not running"));
    });

    for (const [width, height] of [[40, 12], [60, 20]] as const) {
        test(`panels keep their key hints on a ${width}x${height} terminal`, async () => {
            const app = await renderApp({ tags: Array.from({ length: 12 }, (_, i) => `model-${i}`), replies: reply(["short"]) });
            await act(async () => { app.resize(width, height); await Bun.sleep(10); });
            expect(await app.waitForScreen((f) => f.includes("Ask anything"))).toContain("mock-model");
            await app.type("hi"); await app.press("enter");
            await app.waitForScreen(() => app.session.getSnapshot().messages[1]?.status === "completed");
            await app.type("/sessions"); await app.press("enter");
            await app.waitForScreen((f) => f.includes("Saved conversations") && f.includes("Esc close"));
            await app.press("escape");
            await app.waitForScreen((f) => !f.includes("Saved conversations"));
            await app.type("/context"); await app.press("enter");
            await app.waitForScreen((f) => f.includes("Window 4,096") && f.includes("Esc"));
            await app.press("escape");
            await app.waitForScreen((f) => !f.includes("Context inspector"));
            await app.type("/models"); await app.press("enter");
            await app.waitForScreen((f) => f.includes("Models & providers"));
            await app.press("enter");
            await app.waitForScreen((f) => f.includes("model-0") && f.includes("O ID"));
        });
    }
});
