import { realpathSync } from "node:fs";
import { Backend } from "./backend/process";
import { SessionClient } from "./backend/session";
import type { Session } from "./backend/types";
import { HELP, parseOptions } from "./lib/options";
import metadata from "../package.json";

async function main() {
    const options = parseOptions(process.argv.slice(2));
    if (options.help) { console.log(HELP); return; }
    if (options.version) { console.log(`NightOwl ${metadata.version}`); return; }
    // Resolve links here: Rust would also expand 8.3 names and mapped drives, hiding
    // conversations saved under the path this returns.
    const cwd = realpathSync(process.cwd());
    const backend = Backend.start();
    let interactive = false;
    try {
        if (options.list) {
            const sessions = await backend.request<Session[]>("workspace.sessions", { cwd });
            if (sessions.length === 0) console.log("No saved conversations in this workspace.");
            for (const session of sessions) console.log(`${session.id}\t${JSON.stringify(session.title)}`);
            return;
        }
        if (options.importPath) {
            const session = await backend.request<Session>("workspace.import", { cwd, path: options.importPath });
            console.log(`Imported ${session.id}. No model was called. Resume with --resume ${session.id}.`);
            return;
        }
        if (options.exportPath) {
            await backend.request("workspace.export", { cwd, sessionId: options.sessionId, path: options.exportPath });
            console.log(`Exported conversation to ${options.exportPath}. The file contains chat text and task notes.`);
            return;
        }
        if (options.title) {
            const { sessionId } = await backend.request<{ sessionId: string }>("workspace.rename", { cwd, sessionId: options.sessionId, title: options.title });
            console.log(`Renamed ${sessionId}.`);
            return;
        }
        const { session, providers, configProblem } = await SessionClient.open(backend, { cwd, sessionId: options.sessionId, startNew: options.startNew });
        // Help/list/version do not load the native terminal renderer.
        const [{ createCliRenderer }, { createRoot }, { Root }] = await Promise.all([
            import("@opentui/core"), import("@opentui/react"), import("./app"),
        ]);
        const renderer = await createCliRenderer({ targetFps: 60, exitOnCtrlC: false });
        interactive = true;
        // If this process dies, closing the pipe still makes the backend save and exit.
        process.once("exit", () => backend.closeSync());
        process.once("SIGTERM", () => { renderer.destroy(); });
        renderer.once("destroy", () => {
            void backend.close().finally(() => process.exit(0));
        });
        createRoot(renderer).render(<Root session={session} providers={providers}
            initialSetup={options.setup || !providers.hasConfiguration || !!configProblem} />);
    } finally {
        if (!interactive) await backend.close();
    }
}

main().catch((error) => {
    console.error(`NightOwl: ${error instanceof Error ? error.message : String(error)}`);
    process.exitCode = 1;
});
