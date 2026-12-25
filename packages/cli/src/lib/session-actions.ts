import { resolve } from "node:path";
import type { SessionClient } from "../backend/session";

export type SessionAction = "rename" | "export" | "import";

/** Runs a session action from its dialog or from command text; returns the success message. */
export async function runSessionAction(chat: Pick<SessionClient, "rename" | "exportSession" | "importSession">, action: SessionAction, value: string): Promise<string> {
    const text = value.trim();
    if (!text) throw new Error("Enter a value first.");
    if (action === "rename") { await chat.rename(text); return "Conversation renamed."; }
    // Accept quoted paths, as copied from Explorer.
    const path = resolve(text.replace(/^(["'])(.*)\1$/, "$2"));
    if (action === "export") { await chat.exportSession(path); return `Saved ${path}`; }
    await chat.importSession(path);
    return "Imported into a new conversation. Your selected provider is unchanged.";
}
