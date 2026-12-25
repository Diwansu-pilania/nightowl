/**
 * A local stand-in for the providers the Rust backend talks to: an
 * OpenAI-compatible chat endpoint plus Ollama's /api and OpenRouter's catalog
 * and key endpoints (served under /cloud). No network or API key is needed.
 */

export type Script = { chunks: string[]; delayMs?: number; finishReason?: "stop" | "length"; /** Close the connection without finishing. */ cut?: boolean };
export type ChatCall = { model: string; messages: { role: string; content: string }[]; max_tokens?: number; stream?: boolean };

export function startMockProvider(options: { replies?: Record<string, Script>; tags?: string[]; cloudModels?: { id: string; name?: string }[] } = {}) {
    const calls: ChatCall[] = [];
    const requests: { path: string; authorization: string | null }[] = [];
    const encoder = new TextEncoder();
    const server = Bun.serve({
        hostname: "127.0.0.1", port: 0, idleTimeout: 60,
        async fetch(request) {
            const path = new URL(request.url).pathname;
            requests.push({ path, authorization: request.headers.get("Authorization") });
            if (path.endsWith("/chat/completions")) {
                const body = await request.json() as ChatCall;
                calls.push(body);
                const script = options.replies?.[body.model] ?? options.replies?.default ?? { chunks: ["ok"] };
                const event = (delta: object, finish: string | null) =>
                    encoder.encode(`data: ${JSON.stringify({ id: "reply", object: "chat.completion.chunk", choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`);
                const stream = new ReadableStream({
                    async start(controller) {
                        try {
                            for (const chunk of script.chunks) {
                                if (script.delayMs) await Bun.sleep(script.delayMs);
                                controller.enqueue(event({ content: chunk }, null));
                            }
                            if (script.cut) { controller.close(); return; }
                            controller.enqueue(event({}, script.finishReason ?? "stop"));
                            controller.enqueue(encoder.encode("data: [DONE]\n\n"));
                            controller.close();
                        } catch { /* the backend stopped reading (reply cancelled) */ }
                    },
                });
                return new Response(stream, { headers: { "Content-Type": "text/event-stream" } });
            }
            if (path.endsWith("/api/tags")) return Response.json({ models: (options.tags ?? []).map((name) => ({ name })) });
            if (path.endsWith("/api/show")) return Response.json({ capabilities: ["completion"] });
            if (path.endsWith("/cloud/key")) return Response.json({ data: {} });
            if (path.endsWith("/cloud/models")) return Response.json({ data: options.cloudModels ?? [] });
            return new Response("not found", { status: 404 });
        },
    });
    return { origin: `http://127.0.0.1:${server.port}`, calls, requests, stop: () => server.stop(true) };
}
