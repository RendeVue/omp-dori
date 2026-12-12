// Windows voice tests bundle this as omp.exe. It implements the same probe, bridge,
// transcript and noentry behavior as the Unix fake-omp's rpc + turns fixture.
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { appendFileSync, existsSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { createInterface } from "node:readline";

const args = process.argv.slice(2);
const flag = name => args.find(arg => arg.startsWith(`${name}=`))?.slice(name.length + 1);
const send = event => console.log(JSON.stringify(event));
const lease = { held: [], unknown: [] };
const model = { provider: "fake", id: "primary" };

// Use the same authenticated named-pipe helper and PID as the Windows extension.
function bridge(session, file) {
    const { CATALY_BRIDGE_EXE, CATALY_SOCKET, CATALY_LAUNCH } = process.env;
    const child = spawn(CATALY_BRIDGE_EXE, ["--internal-bridge-pipe", CATALY_SOCKET], {
        stdio: ["pipe", "pipe", "ignore"], windowsHide: true,
    });
    const closed = once(child, "close");
    const request = (id, method, params) => child.stdin.write(JSON.stringify({ v: 1, id, method, params }) + "\n");
    let heartbeat;
    createInterface({ input: child.stdout }).on("line", line => {
        if (!line) {
            request(1, "bridge.hello", {
                ext: 1, token: CATALY_LAUNCH, session, file, pid: process.pid, agent: "main",
                version: "fake", idle: true, model_resolution_version: 1, model_change_proof: true,
            });
            heartbeat = setInterval(() => request(0, "bridge.ping", {}), 10000);
            return;
        }
        const cmd = JSON.parse(line).item?.cmd;
        if (cmd?.op === "model.resolve") {
            request(0, "bridge.reply", { n: cmd.n, model_resolution: {
                version: 1, selector: cmd.selector, ...model, upstream: null, observed_upstream: null,
                thinking: { requested: null, observed: null, configured: null },
            } });
        }
    });
    child.once("close", () => clearInterval(heartbeat));
    return async () => {
        clearInterval(heartbeat);
        child.stdin.end();
        child.kill();
        await closed;
    };
}

async function rpc() {
    const dir = flag("--session-dir");
    let sessionFile = flag("--resume") ?? null;
    let sessionId = sessionFile ? sessionFile.split("Z_").at(-1).slice(0, -6) : "probe-session";
    if (dir && !sessionFile) {
        sessionId = randomUUID();
        const stamp = new Date().toISOString().replace(/[:.]/g, "-");
        sessionFile = join(dir, `${stamp}_${sessionId}.jsonl`);
        const header = { type: "session", version: 3, id: sessionId, cwd: process.cwd() };
        writeFileSync(sessionFile, JSON.stringify(header) + "\n");
    }
    const close = sessionFile && bridge(sessionId, sessionFile);
    const noentry = join(dirname(process.execPath), "omp-data", "noentry");
    const state = {
        sessionId, sessionFile, model, isStreaming: false, isCompacting: false, isSettled: true,
        queuedMessageCount: 0, queuedMessages: { steering: [], followUp: [] }, goal: null,
    };
    const append = message => appendFileSync(sessionFile, JSON.stringify({ type: "message", message }) + "\n");
    send({ type: "ready", protocolVersion: 1, supportedProtocolVersions: [1] });
    try {
        for await (const line of createInterface({ input: process.stdin })) {
            const { id, type: command, message } = JSON.parse(line);
            const data = command === "get_state" ? state : command === "get_session_lease" ? lease : {};
            send({ type: "response", id, command, success: true, data });
            if (!["prompt", "follow_up", "steer"].includes(command) || existsSync(noentry)) continue;
            append({ role: "user", content: [{ type: "text", text: message }] });
            send({ type: "agent_start" });
            const answer = { role: "assistant", content: [{ type: "text", text: "ok" }], stopReason: "stop" };
            append({ ...answer, provider: model.provider, model: model.id });
            send({ type: "message_end", message: answer });
            send({ type: "agent_end" });
            send({ type: "prompt_result", id, agentInvoked: true, status: "completed", sessionSettled: true });
            send({ type: "session_settled" });
        }
    } finally {
        await close?.();
    }
}

switch (args[0]) {
    case "--version": console.log("omp/19.1.1"); break;
    case "session": send(lease); break;
    case "--mode": await rpc(); break;
    default: process.exitCode = 1;
}
