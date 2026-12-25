import { runSessionAction, type SessionAction } from "../../lib/session-actions";
import type { Command, CommandContext } from "./types";

/** With text after the command, act immediately; otherwise open its dialog. */
const sessionAction = (action: SessionAction) => async (ctx: CommandContext) => {
    if (!ctx.args) return ctx.chat.openSessionAction(action);
    ctx.toast.show({ message: await runSessionAction(ctx.chat, action, ctx.args), variant: "success" });
};

// Only working alpha features are advertised in the menu.
export const COMMANDS: Command[] = [
    { name: "new", description: "Start a new conversation", value: "/new", action: async (ctx) => {
        if (await ctx.chat.reset()) ctx.toast.show({ message: "Started a new conversation", variant: "success" });
    } },
    { name: "models", description: "Switch provider or model", value: "/models", action: (ctx) => ctx.chat.openModels() },
    { name: "sessions", description: "Browse saved conversations", value: "/sessions", action: (ctx) => ctx.chat.openSessions() },
    { name: "copy", description: "Copy the last reply to the clipboard", value: "/copy", action: (ctx) => {
        const reply = ctx.chat.messages.findLast((message) => message.role === "assistant" && message.content);
        if (!reply) ctx.toast.show({ message: "There is no reply to copy yet." });
        else if (ctx.copy(reply.content)) ctx.toast.show({ message: "Copied the last reply.", variant: "success" });
        else ctx.toast.show({ message: "This terminal does not support copying. Use /export instead.", variant: "error" });
    } },
    { name: "rename", description: "Rename this conversation", value: "/rename", argument: "title", action: sessionAction("rename") },
    { name: "export", description: "Save a portable conversation JSON file", value: "/export", argument: "path", action: sessionAction("export") },
    { name: "import", description: "Import a conversation into this workspace", value: "/import", argument: "path", action: sessionAction("import") },
    { name: "context", description: "Inspect context and adjust token limits", value: "/context", action: (ctx) => ctx.chat.openContext() },
    { name: "memory", description: "Edit this conversation's task notes", value: "/memory", action: (ctx) => ctx.chat.openContext("memory") },
    { name: "compact", description: "Reduce older context locally; keep originals", value: "/compact", action: async (ctx) => {
        await ctx.chat.compact();
        ctx.chat.openContext();
    } },
    { name: "exit", description: "Save and quit", value: "/exit", action: (ctx) => ctx.exit() },
];
