// Cataly bridge for OMP (DESIGN 3.5, 4.3, 10.6; EXT-01 to EXT-37 kept parts), loaded by every OMP process from the
// global extension folder. Inert unless the session carries a Cataly launch token or the session marker and the
// hub accepts it: until then only the session start and switch handlers, no timer, connection or prompt text. An
// accepted session forwards events, offers the hub's tools, appends its guidance and asks it at stop.
// A Tern session also takes commands, fences switches and offers forms. The hub decides.

import { Buffer } from "node:buffer";
import { spawn } from "node:child_process";
import { lstatSync, realpathSync } from "node:fs";
import { dirname, isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";
import type {
	AgentToolResult, BeforeAgentStartEvent, BeforeAgentStartEventResult, ExtensionAPI, ExtensionAskDialogQuestion, ExtensionContext as Ctx,
	MessageEndEvent, SessionStopEventResult, ToolCallEvent, ToolCallEventResult, ToolDefinition, ToolExecutionStartEvent,
} from "@oh-my-pi/pi-coding-agent";
import type { WorkerMemory } from "./worker-memory";

const [PROTOCOL, MODEL_RESOLUTION] = [1, 2];
const VERSION = "0.0.0-source"; // `cataly extension` writes the release file with it filled in (IR req. 5-6)
const [MARKER, DELIVERY] = ["cataly", "cataly-delivery"];
const [CONNECT_MS, HEARTBEAT_MS, SILENT_MS, CHANGE_MS] = [1_000, 15_000, 45_000, 10_000];
const [TOOL_MS, SHELL_MS, STOP_MS, SHUTDOWN_MS] = [5_000, 2_000, 1_000, 500];
const [RECONNECT_MS, RECONNECT_POLL_MS] = [5_000, 50]; // A verdict waits this long for a dropped connection to come back.
const OFFLINE = `the connection to Cataly is down and did not come back within ${RECONNECT_MS / 1000} s`;
const UNACCEPTED = `Cataly has not accepted this session's connection within ${RECONNECT_MS / 1000} s`;
const [BUFFER_EVENTS, BUFFER_BYTES, LINE_MAX, TEXT_CUT, JOBS_KEPT, IDS_KEPT] = [1_000, 1 << 20, 1 << 20, 2_048, 4_096, 1_024];
const BACKOFF_S = [1, 2, 4, 8, 16, 30];
const UNSURE = "the call may still be running or may be done: check what it would change before repeating it.";

type Json = Record<string, unknown>;

/** The published setting handles are optional on older stock hosts. Capture their session
 * scope from an OMP lifecycle hook, not from a later socket callback with no session scope. */
async function keywordSettings(ctx: Ctx): Promise<((id: string) => boolean) | undefined> {
	try {
		const [{ lookup }, { findScopedSettings }] = await Promise.all([
			import("@oh-my-pi/pi-coding-agent/config/registry"),
			import("@oh-my-pi/pi-coding-agent/config/settings"),
		]);
		const scope = findScopedSettings(ctx.cwd);
		if (scope) return id => safe(() => lookup(`magicKeywords.${id}`)?.get(scope)) === true;
	} catch { /* No settings proof; ordinary work and extension commands still work. */ }
}

/** One stream connection, as returned by `Deps.connect`. */
export interface Wire { write(line: string): void; close(): void }

export interface Deps {
	env: Record<string, string | undefined>;
	connect(path: string, onLine: (line: string) => void, onClose: () => void): Promise<Wire>;
	uid(): number;
}

/** The same bounded UTF-8 framing for a Unix socket or a Windows native pipe helper. */
function lineReader(onLine: (line: string) => void, close: () => void): (chunk: Uint8Array) => void {
	let buf = "";
	const utf8 = new TextDecoder(); // streaming: a character split across chunks is kept until its last byte
	return chunk => {
		buf += utf8.decode(chunk, { stream: true });
		if (buf.length > LINE_MAX * 2) return close();
		const lines = buf.split("\n");
		buf = lines.pop()!;
		for (const line of lines) if (line.trim()) onLine(line);
	};
}

export async function unixConnect(path: string, onLine: (line: string) => void, onClose: () => void): Promise<Wire> {
	if (!privateDir(dirname(path), process.getuid?.() ?? -1)) throw new Error("the hub socket's directory is not private");
	let closed = false;
	const end = () => void (closed || ((closed = true), onClose()));
	const close = () => { end(); void pending.then(s => s.end(), () => undefined); };
	const read = lineReader(onLine, close);
	// Bun writes are unbuffered. Keep a short write's UTF-8 suffix (including the newline)
	// ahead of every later frame, even when the socket stopped in the middle of a character.
	const out: Buffer[] = [];
	let queued = 0;
	const drain = (socket: Bun.Socket<unknown>) => {
		while (!closed && out.length) {
			const head = out[0];
			const n = socket.write(head);
			if (n < 0) return close();
			queued -= n;
			if (n < head.length) {
				if (n) out[0] = head.subarray(n);
				return;
			}
			out.shift();
		}
	};
	const pending = Bun.connect({ unix: path, socket: { data: (_s, chunk) => read(chunk), drain, close: end, error: end } });
	const sock = await withTimeout(pending, CONNECT_MS);
	if (!sock || closed) { closed = true; void pending.then(s => s.end(), () => undefined); throw new Error("the hub did not accept a connection within 1 s"); }
	return {
		write(line) {
			if (closed) return;
			const n = out.length ? 0 : sock.write(line);
			if (n < 0) return close();
			const left = Buffer.byteLength(line) - n;
			if (!left) return;
			// Bound a stalled peer to one in-flight line plus the offline buffer budget.
			// Dropping bytes would splice two requests together, so drop the connection instead.
			if (out.length >= BUFFER_EVENTS || queued + left > LINE_MAX + 1 + BUFFER_BYTES) return close();
			out.push(Buffer.from(line).subarray(n));
			queued += left;
		},
		close,
	};
}

/** An absolute helper opens the local pipe and authenticates it before the launch token is sent. */
async function windowsConnect(path: string, onLine: (line: string) => void, onClose: () => void): Promise<Wire> {
	const exe = process.env.CATALY_BRIDGE_EXE ?? join(process.env.LOCALAPPDATA ?? "", "Cataly", "bin", "cataly.exe");
	if (!/^(?:[A-Za-z]:[\\/]|\\\\[^\\]+\\[^\\]+\\)/.test(exe)) throw new Error("Cataly bridge helper is not absolute");
	const child = spawn(exe, ["--internal-bridge-pipe", path], { stdio: ["pipe", "pipe", "ignore"], windowsHide: true });
	const ready = Promise.withResolvers<boolean>();
	let open = false, closed = false;
	const end = () => { if (!closed) { closed = true; child.kill(); ready.resolve(false); onClose(); } };
	const read = lineReader(onLine, end);
	child.stdout.on("data", (chunk: Buffer) => {
		if (open) return read(chunk);
		if (chunk[0] !== 10) return end();
		open = true; ready.resolve(true); read(chunk.subarray(1));
	});
	child.once("error", end).once("close", end);
	child.stdin.once("error", end);
	if (!await withTimeout(ready.promise, CONNECT_MS) || closed) { end(); throw new Error("the hub pipe was not verified"); }
	return { write: line => void (!closed && child.stdin.write(line)), close: end };
}

function withTimeout<T>(p: Promise<T>, ms: number): Promise<T | undefined> {
	return new Promise(resolve => {
		const timer = setTimeout(resolve, ms);
		p.then(resolve, () => resolve(undefined)).finally(() => clearTimeout(timer));
	});
}

/** The user's own directory, mode 0700 or stricter, not a symlink: no other user can stand in for the hub. */
export function privateDir(dir: string, uid: number): boolean {
	const s = safe(() => lstatSync(dir));
	return Boolean(s && !s.isSymbolicLink() && s.isDirectory() && s.uid === uid && (s.mode & 0o077) === 0);
}

/** The hub socket: the launch's `CATALY_SOCKET`, else the per-user default (EXT-33). */
export function socketPath(deps: Deps, platform = process.platform): string {
	const { CATALY_SOCKET: given, XDG_RUNTIME_DIR: run } = deps.env;
	if (platform === "win32") return given ?? ""; // The native helper resolves its default.
	if (given?.startsWith("/") && /[^/]/.test(given)) return given;
	const candidate = run?.startsWith("/") ? `${run}${run.endsWith("/") ? "" : "/"}cataly/hub.sock` : undefined;
	return candidate && Buffer.byteLength(candidate) <= (platform === "darwin" ? 103 : 107) ? candidate : `/tmp/cataly-${deps.uid()}/hub.sock`;
}

/** Runs `fn`; a throw from OMP's side never escapes into the session. */
function safe<T>(fn: () => T): T | undefined {
	try { return fn(); } catch { return undefined; }
}

/** Whether OMP still runs or still owes the delivery of background work this session owns
 * (`ctx.getAsyncJobSnapshot`, EXT req. 30), or `undefined` on an OMP without that call: the hub
 * then keeps its own record of the turn. */
function asyncPending(ctx: Ctx): boolean | undefined {
	const snapshot = safe(() => ctx.getAsyncJobSnapshot?.());
	const delivery = snapshot?.delivery;
	return snapshot ? snapshot.running.length > 0 || Boolean(delivery?.delivering)
		|| (delivery?.queued ?? 0) > 0 || (delivery?.pendingJobIds?.length ?? 0) > 0 : undefined;
}

const marked = (ctx: Ctx) => safe(() => ctx.sessionManager.getBranch().some(e => e.type === "custom" && e.customType === MARKER)) ?? false;
const continuing = (reason: unknown) => reason === "new" || reason === "fork" || reason === "session_branch";

type Model = NonNullable<Ctx["model"]>;

const modelId = (model: Model | undefined) => model ? `${model.provider}/${model.id}` : undefined;

/** Match OMP's single-upstream routing on the live Model (including custom aggregator URLs). */
function upstreamOf(model: Model | undefined): string | undefined {
	const compat = model?.compat;
	if (!compat) return;
	const url = model.baseUrl?.toLowerCase();
	const vercel = model.provider === "vercel-ai-gateway" || url?.includes("ai-gateway.vercel.sh");
	const openrouter = model.provider === "openrouter" || url?.includes("openrouter.ai");
	const routing = vercel && "vercelGatewayRouting" in compat ? compat.vercelGatewayRouting
		: openrouter && "openRouterRouting" in compat ? compat.openRouterRouting : undefined;
	if (routing?.only?.length === 1) return routing.only[0];
}

const lastThinking = (ctx: Ctx) => safe(() => ctx.sessionManager.getEntries().findLast(entry => entry.type === "thinking_level_change"));

/** Agent registry IDs of this realm's accepted sessions and subagents, with the session the hub knows. */
const owners = new Map<string, string>();

/** The bridge state of one OMP process. */
export class Bridge {
	wired = false; role = "none"; key: string | undefined; toolsActive: Promise<unknown> = Promise.resolve();
	guidance = ""; session = ""; ctx!: Ctx;
	// The connection, its numbering, its offline buffer and its reconnect state (EXT req. 13-15).
	wire: Wire | undefined; connecting = false; shutting = false;
	next = 1; seq = 0;
	pending = new Map<number, (v: Json | undefined, refused?: boolean) => void>();
	queue: string[] = []; queued = 0; dropped = 0;
	lastRx = 0; attempt = 0;
	warned = false; lastAnswer = false; shell = false; fallbackTo = "";
	jobs = new Set<string>(); pin: string | undefined;
	// Terminal sessions (DESIGN 4.3): change mark, commands applying, order, delivery outcomes, open forms.
	tern = false; changing = 0; applying = 0; chain = Promise.resolve();
	delivered = new Map<string, { key: string; out: Json }>();
	forms = new Map<string, (answer: unknown) => void>();
	token: string | undefined; parent = "";
	private sessionFile = ""; private reportedCapabilities: string | undefined;
	private helloId: string | undefined; // Private to this bridge, never inherited with the launch token.
	private registered = new Set<string>(); private activeBridgeTools = new Set<string>();
	private switchTo: Json | undefined;
	private thinkingStart: string | undefined;
	private thinkingJournal: { launch?: boolean; saved_auto?: boolean; changed_auto?: boolean } = {};
	private keywordEnabled?: (id: string) => boolean;
	memory?: Promise<WorkerMemory | undefined>;

	constructor(readonly pi: ExtensionAPI, readonly deps: Deps) {
		this.token = deps.env.CATALY_LAUNCH || undefined;
	}

	/** Session start or switch: a candidate connects; anything else stays inert (EXT req. 1-3). A subagent of an
	 * accepted session connects as `sub` with its parent: its spawner's session in this realm, else (inside a hub
	 * launch) its header's parent file, which the hub resolves. Its veto stands first, so no verdict blocks (EXT req. 9). */
	async consider(ctx: Ctx, transition?: Json): Promise<void> {
		const sub = ctx?.agent?.kind === "sub";
		if (sub && (this.wired || this.parent)) return;
		const id = String(ctx.sessionManager?.getSessionId?.() ?? "");
		const file = String(ctx.sessionManager?.getSessionFile?.() ?? "");
		if (this.wired && this.role !== "none") {
			const switched = id !== this.session || file !== this.sessionFile;
			if (switched || transition?.reason === "resume") await this.anchorThinking(ctx, transition?.reason);
			this.ctx = ctx; this.changing = 0;
			if (!switched) return;
			this.jobs.clear(); this.fallbackTo = ""; this.lastAnswer = false;
			this.session = id; this.sessionFile = file;
			owners.set(String(ctx.agent?.id), id);
			const change: Json = this.switchTo = { session: id, file, ...transition };
			const answer = await this.request("bridge.switch", change, TOOL_MS);
			if (this.switchTo !== change) return;
			if (!answer && continuing(change.reason)) return this.wire?.close();
			this.switchTo = undefined;
			this.apply(answer ?? { role: "none" });
			if (this.role !== "none") this.resend();
			this.capabilities();
			return;
		}
		if (sub) {
			const header = this.token ? safe(() => ctx.sessionManager.getHeader()?.parentSession) : undefined;
			[this.parent, this.token] = [owners.get(String(ctx.agent.parentId)) ?? header ?? "", undefined];
			if (!this.parent) return;
			this.pi.on("tool_call", (e, c) => this.veto(e, c));
		} else if (!this.token && !marked(ctx)) return;
		this.ctx = ctx; this.session = id; this.sessionFile = file;
		if (!sub && ctx.mode === "rpc" && this.deps.env.CATALY_MANAGED_SUPERKIT === "on")
			this.keywordEnabled = await keywordSettings(ctx);
		await this.anchorThinking(ctx, transition?.reason);
		await this.connect();
	}

	file(): string { return String(this.ctx?.sessionManager?.getSessionFile?.() ?? ""); }

	/** Stock restores the branch's mode. The hub supplies any launch override from its start specification. */
	private async anchorThinking(ctx: Ctx, reason: unknown): Promise<void> {
		this.thinkingStart = lastThinking(ctx)?.id;
		if (reason === "fork" || reason === "session_branch") return;
		const branch = safe(() => ctx.sessionManager.getBranch()) ?? [];
		// Fresh sessions have no mode to restore. The standalone bridge loads only OMP's session reader when needed;
		// an OMP without that module leaves `saved_auto` unknown instead of stopping the bridge.
		const journal = branch.length ? await import("@oh-my-pi/pi-coding-agent/session/session-context").catch(() => undefined) : undefined;
		const saved = safe(() => journal?.buildSessionContext(branch, branch.at(-1)?.id).configuredThinkingLevel);
		this.thinkingJournal = { launch: reason === undefined && Boolean(this.token), saved_auto: saved === undefined ? undefined : saved === "auto" };
	}

	private observeThinking(ctx: Ctx): void {
		if (ctx.sessionManager.getSessionId() !== this.session || this.file() !== (ctx.sessionManager.getSessionFile() ?? "")) return;
		const entry = lastThinking(ctx);
		if (entry && entry.id !== this.thinkingStart) this.thinkingJournal.changed_auto = (entry.configured ?? entry.thinkingLevel) === "auto";
	}

	private liveModelFacts(ctx: Ctx) {
		this.observeThinking(ctx);
		// Read the live model once so its base identity and route describe the same selection.
		const model = safe(() => ctx.models?.current?.() ?? ctx.model);
		return { model: modelId(model), upstream: upstreamOf(model), thinking: safe(() => this.pi.getThinkingLevel?.()),
			thinking_journal: this.thinkingJournal };
	}

	/** Idle, model, thinking and goal as OMP reports them now (HOST req. 94-95), and whether the
	 * session's background work is still pending: OMP's `isIdle` is true while a turn only awaits
	 * such work, which it resumes on its own, so the hub needs the fact to tell the two apart. */
	facts(ctx: Ctx): Json {
		const goal = safe(() => ctx.sessionModes?.getState().goal);
		return { idle: Boolean(safe(() => ctx?.isIdle?.())), async_pending: asyncPending(ctx),
			...this.liveModelFacts(ctx), goal: goal && { status: goal.status, objective: goal.objective } };
	}

	async connect(): Promise<void> {
		if (this.connecting || this.shutting) return;
		this.connecting = true;
		this.wire = await this.deps.connect(socketPath(this.deps), line => this.receive(line), () => this.closed()).catch(() => undefined);
		if (!this.wire) return this.retry();
		this.lastRx = Date.now();
		const [cwd, agent, mode] = [this.ctx.cwd ?? "", this.ctx.agent?.kind ?? "main", this.ctx.mode ?? ""].map(String);
		const ids = { version: VERSION, token: this.token, key: this.key, session: this.session, file: this.file(), parent: this.parent,
			continuation: continuing(this.switchTo?.reason) ? this.switchTo?.reason : undefined };
		const caps = { model_resolution_version: MODEL_RESOLUTION, model_change_proof: true, renamed_tools: true, memory_version: 1, hello_id: this.helloId ??= crypto.randomUUID() };
		const hello = { ext: PROTOCOL, ...ids, ...caps, pid: process.pid, cwd, agent, mode, marker: marked(this.ctx),
			managed_superkit: this.deps.env.CATALY_MANAGED_SUPERKIT === "on", ...this.facts(this.ctx) };
		let answer = await this.request("bridge.hello", hello, TOOL_MS, true);
		if (answer) this.token = undefined;
		if (!answer || (this.wired && hello.session !== this.session)) return this.retry();
		if (answer.role !== "lead" && answer.role !== "lane") return void (this.apply({ ...answer, role: "none" }), (this.connecting = false));
		[this.attempt, this.key] = [0, String(answer.key ?? "")];
		const change = this.switchTo;
		if (change && continuing(change.reason)) {
			answer = await this.request("bridge.switch", change, TOOL_MS);
			if (this.switchTo !== change) return void (this.connecting = false);
			if (!answer) return this.retry();
			this.switchTo = undefined;
		}
		this.apply(answer);
		if (this.role === "none") return void (this.connecting = false);
		owners.set(String(this.ctx.agent?.id), this.parent || this.session);
		const freshLane = !this.wired && this.role === "lane" && !this.parent && mode === "rpc" && !hello.marker;
		if (!this.wired) this.wire_up(); else this.resend();
		// OMP normally delays creating the file until the first reply. The hub needs the user entry even without a reply.
		if (freshLane) {
			try { await this.ctx.sessionManager.ensureOnDisk(); }
			catch { safe(() => this.ctx.ui.notify("Cataly could not save the new work session before its first reply.", "warning")); }
		}
		this.reportedCapabilities = undefined; // A new connection needs its own snapshot, including after a hub restart.
		this.capabilities();
		this.status(answer.status as string | undefined);
		this.warned = this.connecting = false;
		if (!this.wire) this.retry();
	}

	apply(answer: Json): void {
		const previousRole = this.role;
		this.role = String(answer.role ?? this.role);
		if (typeof answer.key === "string") this.key = answer.key;
		if (typeof answer.guidance === "string") this.guidance = answer.guidance;
		if ("pin" in answer || this.role !== "lane") this.pin = typeof answer.pin === "string" ? answer.pin : undefined;
		if (answer.shell !== undefined) this.shell = Boolean(answer.shell);
		if (typeof answer.tern === "boolean") this.tern = answer.tern;
		if (Array.isArray(answer.tools) || this.role !== previousRole) this.set_tools(answer);
		// The authenticated hub supplies a machine-local path only for enrolled sessions.
		const { session, wire } = this, path = answer.memory_module;
		this.memory = wire && this.key && !this.parent && typeof path === "string" && isAbsolute(path)
			&& ((answer.memory_role === "source" && this.role === "lane") || (answer.memory_role === "sink" && this.role === "lead" && this.deps.env.CATALY_WORKER_MEMORY_SINK === "on"))
			? import(pathToFileURL(path).href).then(m => m.attach(this, answer.memory_role, wire, session, { asyncPending, privateDir, withTimeout })).catch(() => undefined)
			: undefined;
		if (this.role === "none") {
			this.switchTo = undefined;
			[this.key, this.guidance, this.pin, this.shell, this.tern] = [undefined, "", undefined, false, false];
			owners.delete(String(this.ctx?.agent?.id));
			this.queue = []; this.queued = 0; this.dropped = 0;
			this.wire?.close(); this.wire = undefined;
			this.status(undefined);
		} else if (!this.parent && this.ctx && !marked(this.ctx))
			safe(() => this.pi.appendEntry(MARKER, { v: PROTOCOL }));
	}

	/** Reconnect: snapshot first, then what was buffered, then how much was lost (EXT req. 13-14). */
	resend(): void {
		this.send("bridge.event", { kind: "snapshot", session: this.session, role: this.role, ...this.facts(this.ctx), last_seq: this.seq });
		for (const line of this.queue.splice(0)) this.wire?.write(line);
		this.queued = 0;
		if (this.dropped > 0) this.event("dropped", { count: this.dropped });
		this.dropped = 0;
	}

	retry(): void {
		this.wire?.close(); this.connecting = false;
		if (this.shutting) return;
		if (!this.warned) {
			this.warned = true;
			safe(() => this.ctx?.ui?.notify?.("Cataly hub not reachable; retrying.", "warning"));
			this.status("Cataly offline");
		}
		const wait = (BACKOFF_S[this.attempt++] ?? BACKOFF_S.at(-1)!) * 1000;
		this.timer(() => { if (!this.wired || this.role !== "none") void this.connect(); }, wait, false);
	}

	closed(): void {
		this.wire = undefined;
		for (const resolve of this.pending.values()) resolve(undefined);
		if (this.wired && !this.connecting && this.role !== "none" && !this.shutting) this.retry();
	}

	receive(line: string): void {
		this.lastRx = Date.now();
		const msg = safe(() => JSON.parse(line) as Json);
		if (!msg) return;
		const resolve = this.pending.get(Number(msg.id ?? 0));
		if (resolve) return resolve(msg.err ? undefined : ((msg.ok as Json) ?? {}), Boolean(msg.err));
		const { cmd, status } = (msg.item ?? {}) as { cmd?: Json; status?: unknown };
		if (cmd && this.tern && cmd.op === "form") {
			// A form answer does not wait behind a command; the rest run one at a time, after a hello answer read with them (EXT req. 29).
			const resolve = this.forms.get(String(cmd.call));
			resolve?.(cmd.answer);
			return this.send("bridge.reply", { n: cmd.n, ...(resolve ? {} : { refused: "the form was already answered" }) });
		}
		// Scoped extensions may answer without Tern; normal workspace commands still require Tern.
		const wire = this.wire;
		if (cmd) return void (this.chain = this.chain.then(async () => typeof cmd.op === "string" && cmd.op.startsWith("memory.")
			? (await this.memory)?.command(cmd, wire) : this.tern || cmd.op === "model.resolve" ? this.command(cmd) : undefined));
		if (typeof status === "string") this.status(status);
	}

	line(method: string, params: Json, id = 0): string { return `${JSON.stringify({ v: 1, id, method, params })}\n`; }

	send(method: string, params: Json): void { this.wire?.write(this.line(method, params)); }

	/** One event, numbered; buffered while disconnected, oldest dropped first (EXT req. 13). */
	event(kind: string, fields: Json = {}): void {
		this.seq += 1;
		const line = this.line("bridge.event", { seq: this.seq, session: this.session, kind, ...fields });
		if (this.wire) return this.wire.write(line);
		this.queue.push(line);
		this.queued += Buffer.byteLength(line);
		while (this.queue.length > BUFFER_EVENTS || this.queued > BUFFER_BYTES) {
			this.queued -= Buffer.byteLength(this.queue.shift() ?? "");
			this.dropped += 1;
		}
	}

	/** A request answered by the hub, or `undefined` on timeout or disconnect. An early hello's explicit error
	 * is an empty role answer (inert), not an unreachable hub; other requests still fail closed on errors. */
	request(method: string, params: Json, ms: number, early = false): Promise<Json | undefined> {
		if (!this.wire || (!early && !this.key)) return Promise.resolve(undefined);
		const id = this.next++;
		const { promise, resolve } = Promise.withResolvers<Json | undefined>();
		const timer = setTimeout(() => this.pending.get(id)?.(undefined), ms);
		this.pending.set(id, (v, refused) => (this.pending.delete(id), clearTimeout(timer), resolve(refused && early ? {} : v)));
		this.wire.write(this.line(method, params, id));
		return promise;
	}

	/** A verdict the hub must give (shell veto, model barrier). A dropped connection reconnects within about a
	 * second, and a subagent's first hello may still be on its way, so the question waits for an accepted
	 * connection and is asked again once instead of failing at once. `offline` names why no connection carried
	 * it, as opposed to a hub that had it and did not answer. */
	async verdict(method: string, params: Json): Promise<{ answer?: Json; offline?: string }> {
		for (let asked = 0; asked < 2; asked++) {
			const deadline = Date.now() + RECONNECT_MS;
			while (!this.wire || this.connecting || !this.key) {
				// A session the hub gave no role gets no connection again; nothing to wait for.
				const inert = this.wired && this.role === "none";
				if (this.shutting || inert || Date.now() >= deadline)
					return { offline: `${this.wire || this.connecting ? UNACCEPTED : OFFLINE} (reconnect attempt ${this.attempt})` };
				await Bun.sleep(RECONNECT_POLL_MS);
			}
			const wire = this.wire;
			const answer = await this.request(method, params, SHELL_MS);
			if (answer || this.wire === wire) return { answer };
		}
		return { offline: `${OFFLINE} (it dropped twice while asking)` };
	}

	timer(fn: () => void, ms: number, repeat: boolean): void {
		const guarded = () => void safe(fn);
		if (repeat) this.ctx?.setInterval?.(guarded, ms) ?? setInterval(guarded, ms);
		else this.ctx?.setTimeout?.(guarded, ms) ?? setTimeout(guarded, ms);
	}

	status(text: string | undefined): void { safe(() => this.ctx?.ui?.setStatus?.("cataly", text || undefined)); }

	/** Public provenance identifies live integrations; the existing heartbeat also catches delayed MCP registration. */
	private capabilities(heartbeat = false): void {
		if (!this.wire || !this.key) return;
		if (heartbeat && Date.now() - this.lastRx > SILENT_MS) return this.wire.close();
		const active = new Set(this.pi.getActiveTools());
		const nonstock = [...new Set(this.pi.getAllTools()
			.filter(t => active.has(t.name) && t.sourceInfo.source !== "builtin" && !this.registered.has(t.name)).map(t => t.name))].sort();
		const line = this.line("bridge.capabilities", { session: this.session, nonstock });
		if (line !== this.reportedCapabilities) this.wire.write(line);
		this.reportedCapabilities = line;
		if (heartbeat) void Promise.resolve(this.memory).then(memory => this.send("bridge.ping", memory?.watermark() ?? {}));
	}

	private managedWorkflows(ctx: Ctx, packagePath: unknown): string[] | undefined {
		if (typeof packagePath !== "string" || this.role !== "lane" || this.parent || ctx.mode !== "rpc" ||
			this.deps.env.CATALY_MANAGED_SUPERKIT !== "on") return undefined;
		// `skills` is the effective readable registry, not the optionally visible /skill aliases.
		// Older SDK contexts exposed only aliases; absence on those hosts cannot prove a skill.
		const registry = (ctx as Ctx & { skills?: readonly { name: string; filePath: string }[] }).skills;
		const commands = registry ? [] : this.pi.getCommands();
		const admitted = (name: string) => {
			const file = registry ? registry.find(skill => skill.name === name)?.filePath :
				commands.find(cmd => cmd.source === "skill" && cmd.name === `skill:${name}`)?.path;
			return Boolean(file && safe(() => realpathSync(file) === realpathSync(join(packagePath, "skills", name, "SKILL.md"))));
		};
		const workflows = ["super", "super-plan", "super-run", "super-research", "super-graph"].filter(admitted);
		if (!this.keywordEnabled?.("enabled")) return workflows;
		const active = new Set(this.pi.getActiveTools());
		if (admitted("superstack") && !this.pi.getFlag("super-workflows-disabled")) workflows.push("superstack");
		if (this.keywordEnabled("orchestrate") && active.has("task")) workflows.push("orchestrate");
		if (this.keywordEnabled("workflow") && active.has("task") && active.has("eval")) workflows.push("workflowz");
		if (this.keywordEnabled("jevify") && active.has("eval")) workflows.push("jevify");
		return workflows;
	}

	/** Reapply role visibility on every welcome or switch (EXT req. 17); register each tool only once. */
	set_tools(answer: Json): void {
		const pi = this.pi;
		const tools = this.role !== "none" && Array.isArray(answer.tools) ? (answer.tools as Json[]) : [];
		const names = tools.map(def => String(def.name ?? "")).filter(Boolean);
		this.activeBridgeTools = new Set(names);
		for (const def of tools.filter(def => def.name)) {
			const name = String(def.name);
			if (this.registered.has(name)) continue;
			this.registered.add(name);
			// The hub sets each tool's answer deadline (a lane report reads evidence files), and longer ones per op (an answer
			// waits for its post).
			const ms = Number(def.timeout_ms) || TOOL_MS, ops = (def.op_timeout_ms ?? {}) as Json;
			// The op that reads back a call this bridge stopped waiting for, when the hub has one.
			const resultOp = typeof def.result_op === "string" ? def.result_op : undefined;
			const parameters = (def.parameters ?? { type: "object" }) as ToolDefinition["parameters"];
			const [label, description] = [String(def.label ?? name), String(def.description ?? "")];
			const legacyName = typeof def.legacy_name === "string" ? def.legacy_name : undefined;
			// The hub checks every operation, so OMP need not ask (extension API `approval`; a user deny still wins). An
			// `essential` tool stays a direct call, never a bash command, where the outer bash approval would ask.
			const approval = { tier: "write", policy: "allow" } as const;
			const execute: ToolDefinition["execute"] = (callId, params, signal, _u, ctx) =>
				this.tool(name, Number(ops[String((params as Json)?.op)]) || ms, callId, params as Json, ctx, resultOp, signal);
			pi.registerTool({ name, label, description, parameters, approval, legacyName, loadMode: "essential", execute });
		}
		this.toolsActive = this.toolsActive.then(() => safe(() => pi.setActiveTools?.([...(pi.getActiveTools?.() ?? []).filter(name => !this.registered.has(name)), ...names]))).catch(() => undefined);
	}

	/** Install handlers once; commands wait for role-tool activation so goal mode cannot drop a pending tool. */
	wire_up(): void {
		this.wired = true;
		const pi = this.pi;
		this.timer(() => this.capabilities(true), HEARTBEAT_MS, true);
		pi.on("before_agent_start", async (e, ctx) => (await this.barrier(ctx), this.guide(e, ctx)));
		// Lane and terminal hooks, added only once the hub said they apply (EXT req. 1, 32, 34, 38, 42).
		if ((this.shell || this.tern) && !this.parent)
			pi.on("tool_call", (e, ctx) => (this.tern && e.toolName === "ask" ? this.form(e, ctx) : this.shell ? this.veto(e, ctx) : undefined));
		const guard = (_e: unknown, ctx: Ctx) => this.guard(ctx);
		if (this.tern) [pi.on("session_before_switch", guard), pi.on("session_before_branch", guard), pi.on("session_before_tree", guard)];
		pi.on("retry_fallback_applied", e => void (this.fallbackTo = e.to));
		pi.on("session_stop", (_e, ctx) => this.stop(ctx));
		pi.on("session_shutdown", (_e, ctx) => this.shutdown(ctx));
		pi.on("session_branch", (e, ctx) => this.transition("session_branch", e.reason, ctx));
		pi.on("session_tree", (_e, ctx) => this.transition("session_tree", undefined, ctx));
		pi.on("turn_start", async (_e, ctx) => void (this.capabilities(), await this.barrier(ctx), this.main(ctx) && this.event("turn_start")));
		pi.on("message_end", (e, ctx) => this.message(e, ctx));
		pi.on("tool_execution_start", (e, ctx) => this.toolEvent("tool_execution_start", e, ctx));
		pi.on("tool_execution_end", (e, ctx) => this.toolEvent("tool_execution_end", e, ctx, e.result, Boolean(e.isError)));
		pi.on("tool_execution_update", (e, ctx) => this.toolEvent("tool_job_end", e, ctx, e.partialResult));
		// The main agent's events the hub follows, each with the fields it reads; payloads differ across OMP versions.
		const dialog = (e: Json) => ({ call: e.toolCallId ?? e.reviewId, tool: e.toolName, choice: e.choice });
		const on = pi.on as unknown as (event: string, handler: (e: Json, ctx: Ctx) => unknown) => void;
		const forward = (kind: string, fields: (e: Json) => Json = () => ({})) =>
			on(kind, (e, ctx) => this.main(ctx) && this.event(kind, fields(e)));
		for (const kind of ["agent_start", "turn_end", "session_compact", ...(this.tern ? ["session_clear"] : [])]) forward(kind);
		forward("agent_end", e => ({ will_continue: e.willContinue ?? e.yielded, awaiting: e.awaitingAsyncWork }));
		forward("goal_updated", e => ({ status: (e.goal as Json)?.status ?? e.status, objective: (e.goal as Json)?.objective ?? e.objective }));
		for (const kind of ["tool_approval_requested", "tool_approval_resolved", "plan_review_requested", "plan_review_resolved"]) forward(kind, dialog);
	}

	main(ctx: Ctx): boolean { return this.role !== "none" && ctx?.agent?.kind !== "sub"; }

	async transition(kind: string, reason: string | undefined, ctx: Ctx): Promise<void> {
		if (!this.main(ctx)) return;
		await this.consider(ctx, { reason: kind });
		if (!this.main(ctx)) return;
		this.changing = 0; this.jobs.clear();
		this.event(kind, { file: this.file(), reason });
		this.capabilities();
	}

	/** A user's switch, branch or tree move (EXT req. 31; PATCH-01 rules 6-7): cancelled while a hub command is
	 * applied, else marked changing until its after-event or 10 s, when the current session is reported. */
	guard(ctx: Ctx): Json | undefined {
		if (!this.main(ctx)) return;
		if (this.applying > 0) {
			safe(() => ctx?.ui?.notify?.("Cataly is applying a remote command; switch again in a moment.", "warning"));
			return { cancel: true };
		}
		this.observeThinking(ctx); // Retain the latest change before a fork can drop its journal entry.
		const mark = (this.changing = Date.now());
		this.timer(() => this.changing === mark && this.transition("session_current", undefined, ctx), CHANGE_MS, false);
	}

	/** One hub command (EXT req. 25-31), answered with `bridge.reply`. A command for another
	 * session, or during a user's session change, is refused "not current" without calling OMP. */
	async command(c: Json): Promise<void> {
		const current = c.session === this.session && !this.changing;
		this.applying += Number(current);
		const out = current ? await this.toolsActive.then(() => this.run(c, this.ctx)).catch(e => c.op === "model.resolve"
			? { model_unverified: `OMP could not resolve the model ${c.selector}: ${e?.message ?? e}` } : { refused: String(e?.message ?? e) }) : { refused: "not current" };
		this.applying -= Number(current);
		this.send("bridge.reply", { n: c.n, ...out });
	}

	async run(c: Json, ctx: Ctx): Promise<Json> {
		const idle = Boolean(ctx?.isIdle?.());
		if (c.op === "state") return { ...this.facts(ctx), session: this.session, file: this.file() };
		if (c.op === "deliver") return this.deliver(c, idle);
		if (c.op === "interrupt") return idle ? { idle: true } : (ctx.abort(), {});
		if (c.op === "shutdown") return !idle && !c.force ? { refused: "busy: a turn is running" } : (ctx.shutdown(), {});
		if (c.op === "model.resolve" || c.op === "model") {
			const changing = c.op === "model";
			if (changing && !idle) return { refused: "a turn is running" };
			const selector = String((changing ? c.model : c.selector) ?? "");
			const model = ctx.models.resolve(selector);
			if (!model) return { model_unverified: `OMP does not know the model ${selector}` };
			const selection = { provider: model.provider, id: model.id, upstream: upstreamOf(model) ?? null };
			if (!changing) {
				const catalog = safe(() => ctx.models.list());
				const rows = catalog?.filter(entry => entry.provider === selection.provider && entry.id === selection.id);
				return { ...this.liveModelFacts(ctx), model_resolution: { version: MODEL_RESOLUTION, ...selection,
					catalog_upstream: rows?.length === 1 ? upstreamOf(rows[0]) ?? null : undefined,
					route_collision: Boolean(selection.upstream && catalog?.some(entry => modelId(entry) === `${modelId(model)}@${selection.upstream}`)) },
					managed_workflows: this.managedWorkflows(ctx, c.workflow_package) };
			}
			if (c.file !== this.file() || c.provider !== selection.provider || c.id !== selection.id || c.upstream !== selection.upstream) return { refused: "OMP's model resolution changed" };
			if (selection.upstream && typeof ctx.models.current !== "function") return { refused: "OMP does not expose the active model's upstream" };
			if ((await this.pi.setModel(model)) === false) return { refused: "OMP did not set the model" };
			const live = this.liveModelFacts(ctx);
			if (typeof c.thinking !== "string" || live.model !== modelId(model) || (live.upstream ?? null) !== selection.upstream) return live;
			// Both supported stock runtimes accept auto despite the narrower SDK type.
			this.pi.setThinkingLevel(c.thinking as Parameters<ExtensionAPI["setThinkingLevel"]>[0]);
			return this.liveModelFacts(ctx);
		}
		if (c.op !== "goal" && c.op !== "resume_paused_goal") return { refused: `unknown command ${c.op}` };
		if (!ctx?.sessionModes) return { refused: "goal control needs OMP's TUI session modes" };
		if (c.op === "resume_paused_goal" && (c.session !== ctx.sessionManager.getSessionId() || c.file !== this.file()
			|| !idle || asyncPending(ctx) || ctx.sessionModes.getState().goal?.status !== "paused"))
			return { refused: "the selected Tern goal is no longer idle and paused" };
		const done = await ctx.sessionModes.set({ mode: "goal", action: c.op === "goal" ? c.action : "resume", objective: c.objective } as Parameters<typeof ctx.sessionModes.set>[0]);
		return done?.ok === false ? { refused: `${done.code}: ${done.message}` } : this.facts(ctx);
	}

	/** Deliver (EXT req. 25, 29): a custom message carrying the delivery ID (wake), or a steer of
	 * the running turn; a repeated ID returns the first outcome without calling OMP again. */
	async deliver(c: Json, idle: boolean): Promise<Json> {
		const [id, text] = [String(c.id ?? ""), String(c.text ?? "")];
		const key = `${c.mode}\n${text}`;
		const seen = this.delivered.get(id);
		if (seen) return seen.key === key ? seen.out : { refused: "this delivery ID came with other text" };
		const out = c.mode === "steer" && idle ? { refused: "no running turn to steer" } : { sent: true };
		if (c.mode !== "steer") {
			await this.pi.sendMessage({ customType: DELIVERY, content: text, display: true, details: { delivery: id } },
				{ triggerTurn: true, deliverAs: "followUp" });
		} else if (!idle) await this.pi.sendUserMessage(text, { deliverAs: "steer" });
		this.delivered.set(id, { key, out });
		if (this.delivered.size > IDS_KEPT) this.delivered.delete(this.delivered.keys().next().value ?? "");
		return out;
	}

	/** Form interception (EXT req. 42): the hub may mirror the ask tool's questions; the local dialog
	 * stays usable, the first answer wins and the other is withdrawn. */
	async form(e: ToolCallEvent, ctx: Ctx): Promise<ToolCallEventResult | undefined> {
		const ask = ctx?.ui?.askDialog;
		if (!this.main(ctx) || typeof ask !== "function") return;
		const call = String(e.toolCallId ?? "");
		const offer = await this.request("bridge.form", { session: this.session, call, input: e.input }, TOOL_MS);
		if (!offer?.mirrored) return;
		const local = new AbortController();
		const forms = Promise.withResolvers<unknown>();
		this.forms.set(call, forms.resolve);
		const remote = forms.promise.then(answer => ({ by: "Discord", answer }));
		const questions = (e.input as Json)?.questions as ExtensionAskDialogQuestion[];
		const here = Promise.resolve(safe(() => ask.call(ctx.ui, questions, { signal: local.signal })))
			.catch(() => undefined)
			.then(answer => ({ by: "the terminal", answer }));
		const won = await Promise.race([here, remote]);
		this.forms.delete(call); local.abort();
		this.event("form_closed", { call, by: won.by });
		return { block: true, reason: won.answer === undefined ? "The user dismissed the question."
			: `The user answered (at ${won.by}): ${JSON.stringify(won.answer)}` };
	}

	/** Shell and spawn calls (EXT req. 32-35): the hub judges their facts; no answer blocks. */
	async veto(e: ToolCallEvent, ctx: Ctx): Promise<ToolCallEventResult | undefined> {
		const tool = String(e.toolName ?? "");
		if (tool !== "bash" && tool !== "task") return undefined;
		const file = this.file();
		const saved = tool === "task" && file !== "" && (await Bun.file(file).exists());
		const params = { session: this.session, agent: ctx?.agent?.id, call: e.toolCallId, tool, command: (e.input as Json | undefined)?.command, saved };
		const { answer, offline } = await this.verdict("bridge.shell", params);
		if (answer?.allow) return undefined;
		const silent = offline ? `No command ran: ${offline}. Nothing was started; try the command again.`
			: "No command ran: Cataly did not answer within 2 s. Report a blocker (kind waiting).";
		return { block: true, reason: String(answer?.reason || silent) };
	}

	/** Model barrier (EXT req. 38-39): the hub judges what OMP runs; a hold or no answer aborts. */
	async barrier(ctx: Ctx): Promise<void> {
		if (!this.pin || ctx?.agent?.kind === "sub") return;
		const facts = { session: this.session, ...this.liveModelFacts(ctx), fallback: this.fallbackTo };
		const { answer, offline } = await this.verdict("bridge.model", facts);
		if (answer?.allow) return;
		if (offline) safe(() => ctx?.ui?.notify?.(`Turn stopped: ${offline}.`, "warning"));
		safe(() => ctx?.abort?.());
	}

	/** Appends the hub's guidance once to the prompt list OMP passes in (EXT req. 36): a root session's to its main
	 * agent, a subagent bridge's (it has a parent) to that subagent. */
	guide(e: BeforeAgentStartEvent, ctx: Ctx): BeforeAgentStartEventResult | undefined {
		const prompt: unknown = e.systemPrompt;
		const own = this.parent ? this.role !== "none" && ctx?.agent?.kind === "sub" : this.main(ctx);
		if (!own || !this.guidance || !Array.isArray(prompt) || prompt.includes(this.guidance)) return;
		return prompt.every(b => typeof b === "string") ? { systemPrompt: [...prompt, this.guidance] } : undefined;
	}

	/** Messages, with the delivery ID of a delivered custom message as its receipt (EXT req. 27). */
	message(e: MessageEndEvent, ctx: Ctx): void {
		if (!this.main(ctx)) return;
		const ev = e as unknown as Json;
		const m = (ev.message ?? ev) as Json;
		const [role, content] = [String(m.role ?? ""), m.content] as const;
		if (role !== "user" && role !== "assistant" && !(role === "custom" && m.display)) return;
		const all = typeof content === "string" ? content : (Array.isArray(content) ? content as Json[] : [])
			.flatMap(b => (b?.type === "text" && typeof b.text === "string" ? [b.text] : [])).join("\n");
		// A UTF-16 unit needs at least one UTF-8 byte; encodeInto stops before splitting a scalar.
		const { read } = new TextEncoder().encodeInto(all.slice(0, TEXT_CUT + 1), new Uint8Array(TEXT_CUT));
		const visible = { text: all.slice(0, read).toWellFormed(), truncated: read < all.length };
		const stop = m.stopReason as string | undefined;
		if (role === "assistant") this.lastAnswer = visible.text.trim() !== "" && stop === "stop";
		const delivery = (m.details as Json | undefined)?.delivery;
		this.event("message_end", { role, ...visible, stop, entry: ev.entryId ?? m.id, at: m.timestamp, ...(delivery ? { delivery, file: this.file() } : {}) });
	}

	/** Track running jobs by call, forwarding only the first terminal update for each. */
	private toolEvent(
		kind: "tool_execution_start" | "tool_execution_end" | "tool_job_end",
		e: Pick<ToolExecutionStartEvent, "toolCallId" | "toolName">, ctx: Ctx, result?: unknown, error?: boolean,
	): void {
		if (!this.main(ctx)) return;
		const call = String(e.toolCallId ?? "");
		const job = ((result as Json | undefined)?.details as Json | undefined)?.async as Json | undefined;
		if (kind === "tool_job_end" && (!this.jobs.has(call) || !job || job.state === "running")) return;
		if (job?.state === "running") {
			this.jobs.add(call);
			if (this.jobs.size > JOBS_KEPT) this.jobs.delete(this.jobs.values().next().value ?? "");
		} else this.jobs.delete(call);
		const fields = kind === "tool_execution_start" ? { tool: String(e.toolName ?? ""), cwd: ctx.cwd }
			: { tool: e.toolName, error, job: job?.jobId, state: job?.state };
		this.event(kind, { call, ...fields });
	}

	/** Forward the hub's tool call; the hub owns its validation and effects. Without its answer in time, or when the turn
	 * is stopped first, the call may still run there: the error names the call and the op that reads its result back. A
	 * stop never waits for the hub: OMP confirms an abort only once every tool call has ended. */
	async tool(name: string, ms: number, callId: string, params: Json, ctx: Ctx, resultOp?: string, signal?: AbortSignal): Promise<AgentToolResult> {
		if (!this.main(ctx) || !this.activeBridgeTools.has(name)) throw new Error(`${name} is not available in this session.`);
		const call = { session: this.session, agent: ctx?.agent?.id, call: callId, tool: name, input: params };
		const stopped = Promise.withResolvers<"stopped">();
		if (signal?.aborted) stopped.resolve("stopped");
		else signal?.addEventListener("abort", () => stopped.resolve("stopped"), { once: true });
		const answer = await Promise.race([this.request("bridge.tool", call, ms), stopped.promise]);
		const unsure = resultOp
			? `the call may still be running or may be done. Do not repeat it: read its result with op ${resultOp}, call "${callId}".`
			: UNSURE;
		if (answer === "stopped") throw new Error(`Stopped before Cataly answered: ${unsure}`);
		if (!answer) throw new Error(resultOp ? `Cataly did not answer within ${ms / 1000} s; ${unsure}` : `Cataly did not answer in time: ${UNSURE}`);
		if (answer.error) throw new Error(String(answer.text ?? ""));
		return { content: [{ type: "text", text: String(answer.text ?? "") }] };
	}

	/** Stop gate (EXT req. 41): continue once with the hub's reminder; otherwise stop. */
	async stop(ctx: Ctx): Promise<SessionStopEventResult | undefined> {
		if (!this.main(ctx) || this.role !== "lead") return undefined;
		const answer = await this.request("bridge.stop", { session: this.session, answered: this.lastAnswer }, STOP_MS);
		this.lastAnswer = false;
		const context = answer?.context;
		return typeof context === "string" && context ? { continue: true, additionalContext: context } : undefined;
	}

	async shutdown(ctx: Ctx): Promise<void> {
		if (ctx?.agent?.kind === "sub" && !this.parent) return; // a subagent's own bridge closes for it
		if (!this.parent) this.event("session_shutdown");
		this.shutting = true;
		if (this.wire) await Bun.sleep(SHUTDOWN_MS / 10);
		void (this.wire?.close(), (this.wire = undefined));
	}
}

/** The factory: two handlers, nothing else, until the hub accepts the session (EXT req. 1). */
export function bridge(pi: ExtensionAPI, deps: Deps): Bridge {
	const b = new Bridge(pi, deps);
	pi.on("session_start", (_e, ctx) => b.consider(ctx));
	pi.on("session_switch", (e, ctx) => b.consider(ctx, { reason: e.reason }));
	return b;
}

export default function cataly(pi: ExtensionAPI): void {
	bridge(pi, { env: process.env, connect: process.platform === "win32" ? windowsConnect : unixConnect, uid: () => process.getuid?.() ?? 0 });
}
