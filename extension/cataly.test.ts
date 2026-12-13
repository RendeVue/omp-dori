// Bridge tests (DESIGN 10.4): a fake OMP extension API and a fake hub connection. Run with
// `bun test extension/`.
import { expect, spyOn, test } from "bun:test";
import { bridge, type Bridge, type Deps, socketPath, type Wire } from "./cataly";
import { ctxOf, fakePi, laneCtx, laneHub } from "./fakes";

// Switches with a saved branch use OMP's real journal reader even with a fake hub. Load it
// before any test starts so the cold dependency load on Windows isn't part of a test deadline.
await import("@oh-my-pi/pi-coding-agent/session/session-context");

/** A fake hub: answers hello with `role`, tools with an echo, stop with a reminder. */
function fakeHub(role: string, sent: any[], connects: { n: number }): Deps["connect"] {
	return async (_path, onLine, _onClose): Promise<Wire> => {
		connects.n += 1;
		return {
			write(line: string) {
				const msg = JSON.parse(line);
				sent.push(msg);
				const reply = (ok: unknown) => queueMicrotask(() => onLine(JSON.stringify({ v: 1, id: msg.id, ok })));
				if (msg.method === "bridge.hello")
					reply({ role, key: "k1", guidance: "GUIDE", tools: [{ name: "cataly", legacy_name: "cataly_lead", description: "d", parameters: { type: "object" } }] });
				if (msg.method === "bridge.tool") reply({ text: `did ${msg.params.input.op}` });
				if (msg.method === "bridge.stop") reply({ context: msg.params.answered ? null : "owed" });
			},
			close() {},
		};
	};
}

// The 5 ms bound is asserted on the fastest of several runs: one run under host load can stall
// for longer while the code is fine, and load only adds time, so the fastest run is closest to the
// code's own cost.
test("an ordinary session registers only start and switch and never connects (check 11)", async () => {
	const costs: number[] = [];
	for (let run = 0; run < 7; run++) {
		const pi = fakePi();
		const connects = { n: 0 };
		const t0 = performance.now();
		bridge(pi, { env: {}, connect: fakeHub("lead", [], connects), uid: () => 1000 });
		await pi.emit("session_start", { type: "session_start" }, ctxOf(pi));
		costs.push(performance.now() - t0);
		expect([...pi.handlers.keys()].sort()).toEqual(["session_start", "session_switch"]);
		expect(connects.n).toBe(0);
		expect(pi.tools.length).toBe(0);
	}
	const cost = Math.min(...costs);
	expect(cost).toBeLessThan(5);
	console.log(`inert start-up cost: ${cost.toFixed(3)} ms (fastest of ${costs.map(c => c.toFixed(3)).join(", ")})`);
});

test("a launched session is accepted, gets its tool and guidance, forwards calls and the stop", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	const connects = { n: 0 };
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok", CATALY_SOCKET: "/x.sock" }, connect: fakeHub("lead", sent, connects), uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	expect(connects.n).toBe(1);
	expect(sent[0].method).toBe("bridge.hello");
	expect(sent[0].params).toMatchObject({ ext: 1, token: "tok", session: "s1", agent: "main", renamed_tools: true });
	expect(b.token).toBeUndefined();
	expect(pi.tools.map(t => t.name)).toEqual(["cataly"]);
	// A direct call only: never mounted as a bash command, and OMP runs it without asking.
	expect(pi.tools[0]).toMatchObject({ loadMode: "essential", legacyName: "cataly_lead", approval: { tier: "write", policy: "allow" } });
	const prompt = await pi.emit("before_agent_start", { systemPrompt: ["BASE"] }, ctx);
	expect(prompt).toEqual({ systemPrompt: ["BASE", "GUIDE"] });
	expect(await pi.emit("before_agent_start", { systemPrompt: ["BASE", "GUIDE"] }, ctx)).toBeUndefined();
	expect(await pi.emit("before_agent_start", { systemPrompt: "BASE" }, ctx)).toBeUndefined();
	expect(await pi.emit("before_agent_start", { systemPrompt: ["BASE"] }, ctxOf(pi, "sub"))).toBeUndefined();
	const result = await pi.tools[0].execute("call-1", { op: "requests" }, undefined, undefined, ctx);
	expect(result.content[0].text).toBe("did requests");
	expect(sent.find(m => m.method === "bridge.tool").params).toMatchObject({ call: "call-1", tool: "cataly", session: "s1" });
	expect(await pi.emit("session_stop", {}, ctx)).toEqual({ continue: true, additionalContext: "owed" });
	await pi.emit("message_end", { message: { role: "assistant", content: [{ type: "text", text: "done" }], stopReason: "stop" } }, ctx);
	expect(await pi.emit("session_stop", {}, ctx)).toBeUndefined();
	const end = sent.find(m => m.params?.kind === "message_end");
	expect(end.params).toMatchObject({ role: "assistant", text: "done", truncated: false });
});

test("message_end previews keep a whole-character UTF-8 prefix of at most 2 KiB", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	bridge(pi, { env: { CATALY_LAUNCH: "tok" }, connect: fakeHub("lead", sent, { n: 0 }), uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	const textBlock = (text: string) => ({ type: "text", text });
	const exact = "a".repeat(2042) + "\n\n😀";
	const exactBlocks = [
		textBlock("a".repeat(2042)), { type: "thinking", thinking: "hidden" }, textBlock(""),
		textBlock("😀"), { type: "toolCall", name: "hidden" },
	];
	for (const [content, text, truncated, answered] of [
		["a".repeat(2047) + "😀x", "a".repeat(2047), true, true],
		["한".repeat(1_000_000), "한".repeat(682), true, true],
		[exactBlocks, exact, false, true],
		[[...exactBlocks, textBlock("")], exact, true, true],
		[[textBlock("a".repeat(2047)), textBlock("")], "a".repeat(2047) + "\n", false, true],
		[[textBlock(""), textBlock("한")], "\n한", false, true],
		["\uFEFF\uD800x\uDC00", "\uFEFF\uFFFDx\uFFFD", false, true],
		[" ".repeat(2048) + "x", " ".repeat(2048), true, false],
	] as const) {
		await pi.emit("message_end", { message: { role: "assistant", content, stopReason: "stop" } }, ctx);
		const end = sent.findLast(m => m.params?.kind === "message_end");
		expect(end.params).toMatchObject({ role: "assistant", text, truncated });
		expect(new TextEncoder().encode(end.params.text).byteLength).toBeLessThanOrEqual(2048);
		expect(await pi.emit("session_stop", {}, ctx)).toEqual(answered ? undefined : { continue: true, additionalContext: "owed" });
	}
});

test.each([
	["lane", "rpc", false, 1], ["lane", "rpc", true, 0], ["lane", "tui", false, 0],
	["lead", "rpc", false, 0], ["none", "rpc", false, 0],
] as const)("first acceptance persists only fresh headless lanes (%s, %s, marked=%s)", async (role, mode, marked, expected) => {
	const pi = fakePi();
	const ctx = ctxOf(pi);
	ctx.mode = mode;
	if (marked) pi.appendEntry("cataly", { v: 1 });
	let saves = 0;
	Object.assign(ctx.sessionManager, { ensureOnDisk: async () => { saves++; } });
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok" }, connect: fakeHub(role, [], { n: 0 }), uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	expect(saves).toBe(expected);
	if (expected) {
		pi.entries.length = 0;
		await b.connect();
		expect(saves).toBe(1);
	}
});

test("a failed kickoff save warns without dropping the accepted lane", async () => {
	const pi = fakePi();
	const ctx = ctxOf(pi);
	const notify = spyOn(ctx.ui, "notify");
	Object.assign(ctx.sessionManager, { ensureOnDisk: async () => { throw new Error("disk full"); } });
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok" }, connect: fakeHub("lane", [], { n: 0 }), uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	expect(notify).toHaveBeenCalledWith("Cataly could not save the new work session before its first reply.", "warning");
	expect(b.role).toBe("lane");
	expect(b.connecting).toBe(false);
});

test("role none leaves the session inert", async () => {
	const pi = fakePi();
	const connects = { n: 0 };
	bridge(pi, { env: { CATALY_LAUNCH: "used" }, connect: fakeHub("none", [], connects), uid: () => 1 });
	await pi.emit("session_start", {}, ctxOf(pi));
	expect(connects.n).toBe(1);
	expect([...pi.handlers.keys()].sort()).toEqual(["session_start", "session_switch"]);
	expect(pi.tools.length).toBe(0);
});

test.each(["close", "timeout"])("an unanswered first hello retries after %s with backoff and its launch identity", async failure => {
	const pi = fakePi();
	const hellos: Record<string, unknown>[] = [];
	let helloSent = Promise.withResolvers<void>();
	const retries: { fn: () => void; ms: number }[] = [];
	const deadlines = new Map<unknown, { fn: () => void; ms: number }>();
	// Drive the real request timeout and the context's retry timers without sleeping.
	const set = spyOn(globalThis, "setTimeout").mockImplementation((fn, ms) => {
		const timer = { fn: () => fn(), ms: ms ?? 0 };
		deadlines.set(timer, timer);
		// Only our clearTimeout sees this opaque fake handle; no native timer is created.
		return timer as unknown as NodeJS.Timeout;
	});
	const clear = spyOn(globalThis, "clearTimeout").mockImplementation(timer => void deadlines.delete(timer));
	const warnings: string[] = [];
	let close: () => void = () => {};
	const b = bridge(pi, {
		env: { CATALY_LAUNCH: "tok" }, uid: () => 1,
		connect: async (_path, onLine, onClose) => {
			close = onClose;
			return {
				write(line) {
					const msg = JSON.parse(line);
					if (msg.method !== "bridge.hello") return;
					hellos.push(msg.params);
					helloSent.resolve();
					if (hellos.length <= 2) {
						if (failure === "close") queueMicrotask(onClose);
					} else queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok: {
						role: "lead", key: "accepted", guidance: "GUIDE", tools: [{ name: "cataly" }],
					} })));
				},
				close: onClose,
			};
		},
	});
	const connect = spyOn(b, "connect");
	const base = ctxOf(pi);
	const ctx = { ...base, ui: { ...base.ui, notify: (text: string) => warnings.push(text) },
		setTimeout: (fn: () => void, ms: number) => (retries.push({ fn, ms }), 0) };
	const finish = async (pending: Promise<unknown>) => {
		await helloSent.promise;
		helloSent = Promise.withResolvers<void>();
		if (failure === "timeout" && hellos.length <= 2) {
			expect(deadlines.size).toBe(1);
			const timer = [...deadlines.values()][0];
			expect(timer.ms).toBe(5_000);
			timer.fn();
		}
		await pending;
	};
	try {
		await finish(pi.emit("session_start", {}, ctx));
		for (const delay of [1_000, 2_000]) {
			expect(retries).toHaveLength(1);
			expect(b.wired).toBe(false);
			expect(b.token).toBe("tok");
			expect(b.wire).toBeUndefined();
			expect(pi.tools).toHaveLength(0);
			const retry = retries.shift()!;
			expect(retry.ms).toBe(delay);
			retry.fn();
			await finish(connect.mock.results.at(-1)!.value);
		}
		expect(hellos).toHaveLength(3);
		expect(hellos[0].hello_id).toBeString();
		expect(String(hellos[0].hello_id).length).toBeGreaterThan(0);
		for (const hello of hellos) expect(hello).toMatchObject({ token: "tok", session: "s1", hello_id: hellos[0].hello_id });
		expect(b.token).toBeUndefined();
		expect(b.role).toBe("lead");
		expect(b.key).toBe("accepted");
		expect(b.guidance).toBe("GUIDE");
		expect(b.wired).toBe(true);
		expect(b.connecting).toBe(false);
		expect(b.attempt).toBe(0);
		expect(pi.tools.map(t => t.name)).toEqual(["cataly"]);
		expect(pi.entries).toHaveLength(1);
		expect(warnings).toHaveLength(1);
		expect(deadlines.size).toBe(0);
		expect(retries).toHaveLength(0);
		close();
		expect(retries.map(t => t.ms)).toEqual([1_000]);
	} finally {
		b.shutting = true;
		set.mockRestore(); clear.mockRestore(); connect.mockRestore();
	}
});

test.each(["none", "err"])("an explicit hello %s reply stays inert without retrying", async refusal => {
	const pi = fakePi();
	const retries: number[] = [];
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok" }, uid: () => 1,
		connect: async (_path, onLine, onClose) => ({
			write(line) {
				const { id } = JSON.parse(line);
				queueMicrotask(() => onLine(JSON.stringify({ id, ...(refusal === "none"
					? { ok: { role: "none" } } : { err: { code: "bad_request", message: "refused" } }) })));
			},
			close: onClose,
		}),
	});
	await pi.emit("session_start", {}, { ...ctxOf(pi), setTimeout: (_fn: () => void, ms: number) => (retries.push(ms), 0) });
	expect(b.token).toBeUndefined();
	expect(b.wire).toBeUndefined();
	expect(b.connecting).toBe(false);
	expect(b.wired).toBe(false);
	expect(b.role).toBe("none");
	expect(pi.tools).toHaveLength(0);
	expect(retries).toHaveLength(0);
});

test.each(["none", "err", "lost"])("an accepted session's reconnect retries only when the answer is lost (%s)", async reply => {
	const pi = fakePi();
	const retries: { fn: () => void; ms: number }[] = [];
	const keys: unknown[] = [];
	let close: () => void = () => {};
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok" }, uid: () => 1,
		connect: async (_path, onLine, onClose) => {
			close = onClose;
			return {
				write(line) {
					const msg = JSON.parse(line);
					if (msg.method !== "bridge.hello") return;
					keys.push(msg.params.key);
					if (keys.length === 2 && reply === "lost") return queueMicrotask(onClose);
					const answer = keys.length !== 2 ? { ok: { role: "lane", key: `k${keys.length}`, tools: [{ name: "cataly_work" }] } }
						: reply === "none" ? { ok: { role: "none", reason: "not a session of this hub" } }
						: { err: { code: "bad_request", message: "refused" } };
					queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ...answer })));
				},
				close: onClose,
			};
		},
	});
	const connect = spyOn(b, "connect");
	try {
		await pi.emit("session_start", {}, { ...ctxOf(pi),
			setTimeout: (fn: () => void, ms: number) => (retries.push({ fn, ms }), 0) });
		close();
		expect(retries.map(r => r.ms)).toEqual([1_000]);
		retries.shift()!.fn();
		await connect.mock.results.at(-1)!.value;
		if (reply !== "lost") {
			// A definite refusal is final: no reconnect polls a hub that does not know the session.
			expect(b.role).toBe("none");
			expect(b.wire).toBeUndefined();
			expect(b.connecting).toBe(false);
			expect(retries).toHaveLength(0);
			expect(keys).toEqual([undefined, "k1"]);
			return;
		}
		expect(retries.map(r => r.ms)).toEqual([2_000]);
		retries.shift()!.fn();
		await connect.mock.results.at(-1)!.value;
		expect(keys).toEqual([undefined, "k1", "k1"]);
		expect([b.role, b.key, b.attempt]).toEqual(["lane", "k3", 0]);
		expect(retries).toHaveLength(0);
	} finally {
		b.shutting = true;
		close();
		connect.mockRestore();
	}
});

test.each(["session_switch", "session_branch", "session_tree"])("a switch replaces role tools and none clears authority without reconnecting (%s)", async event => {
	const pi = fakePi();
	// A delayed initial activation must not put the lead tool back after the role changes.
	const activating = Promise.withResolvers<void>();
	const activate = pi.setActiveTools;
	let first = true;
	pi.setActiveTools = async names => {
		if (first) { first = false; await activating.promise; }
		activate(names);
	};
	let session = "s1", role = "lead", closed = 0, retries = 0;
	const connect: Deps["connect"] = async (_path, onLine, onClose) => ({
		write(line) {
			const msg = JSON.parse(line);
			if (msg.method !== "bridge.hello" && msg.method !== "bridge.switch") return;
			const ok = { role, key: "key", guidance: role, shell: role !== "none", pin: role === "lane" ? "fake/primary" : null,
				tools: role === "none" ? [] : [{ name: role === "lead" ? "cataly" : "cataly_work", parameters: { type: "object" } }] };
			queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok })));
		},
		close() { closed += 1; onClose(); },
	});
	const ctx = { ...ctxOf(pi), setTimeout: () => { retries += 1; return 0; } };
	ctx.sessionManager.getSessionId = () => session;
	const b = bridge(pi, { env: { CATALY_LAUNCH: "token" }, connect, uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	const leadTool = pi.tools[0];
	role = "lane"; session = "lane-session";
	await pi.emit(event, { reason: "resume" }, ctx);
	activating.resolve();
	await b.toolsActive;
	expect(pi.active()).toEqual(["read", "bash", "cataly_work"]);
	expect(b.pin).toBe("fake/primary");
	await expect(leadTool.execute("old-lead", {}, undefined, undefined, ctx)).rejects.toThrow("not available");
	role = "lead"; session = "s1";
	await pi.emit(event, { reason: "resume" }, ctx);
	await b.toolsActive;
	expect(pi.active()).toEqual(["read", "bash", "cataly"]);
	expect(b.pin).toBeUndefined();
	expect(pi.tools.filter(t => t.name === "cataly").length).toBe(1);
	role = "none"; session = "unrelated";
	await pi.emit(event, { reason: "resume" }, ctx);
	await b.toolsActive;
	expect(pi.active()).toEqual(["read", "bash"]);
	expect([b.role, b.key, b.guidance, b.shell, b.wire]).toEqual(["none", undefined, "", false, undefined]);
	expect(closed).toBe(1);
	expect(retries).toBe(0);
	expect(await pi.emit("before_agent_start", { systemPrompt: ["BASE"] }, ctx)).toBeUndefined();
	await expect(leadTool.execute("after-none", {}, undefined, undefined, ctx)).rejects.toThrow("not available");
});

test.each(["lead", "lane"])("a copied transcript with the same ID is rechecked (%s)", async role => {
	const pi = fakePi(), sent: any[] = [];
	let file = "/s/s1.jsonl";
	const ctx = ctxOf(pi);
	ctx.sessionManager.getSessionFile = () => file;
	const connect: Deps["connect"] = async (_path, onLine, onClose) => ({
		write(line) {
			const msg = JSON.parse(line);
			sent.push(msg);
			const reply = (ok: unknown) => queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok })));
			if (msg.method === "bridge.hello") reply({ role, key: "key", tern: true,
				tools: [{ name: `cataly_${role}`, parameters: { type: "object" } }] });
			if (msg.method === "bridge.switch") reply({ role: "none" });
		},
		close: onClose,
	});
	const b = bridge(pi, { env: { CATALY_LAUNCH: "token" }, connect, uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	await b.toolsActive;
	expect(pi.active()).toContain(`cataly_${role}`);
	await pi.emit("session_switch", { reason: "resume" }, ctx);
	expect(sent.filter(m => m.method === "bridge.switch")).toEqual([]);
	// OMP mutates the same session manager; reading the old context cannot recover its old path.
	file = "/s/copied.jsonl";
	await pi.emit("session_switch", { reason: "resume" }, ctx);
	await b.toolsActive;
	expect(sent.filter(m => m.method === "bridge.switch")).toMatchObject([
		{ params: { session: "s1", file, reason: "resume" } },
	]);
	expect(b.role).toBe("none");
	expect(pi.active()).toEqual(["read", "bash"]);
	await expect(pi.tools[0].execute("copied", {}, undefined, undefined, ctx)).rejects.toThrow("not available");
});

test.each(["offline", "disconnect"])("a missing switch reply drops authority and cancels queued reconnects (%s)", async mode => {
	const pi = fakePi();
	let session = "s1", connections = 0;
	let disconnect: (() => void) | undefined;
	const retries: (() => void)[] = [];
	const connect: Deps["connect"] = async (_path, onLine, onClose) => {
		connections += 1;
		disconnect = onClose;
		return {
			write(line) {
				const msg = JSON.parse(line);
				if (msg.method === "bridge.hello") queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok: {
					role: "lead", key: "old-key", tools: [{ name: "cataly", parameters: { type: "object" } }],
				} })));
				if (msg.method === "bridge.switch") onClose();
			},
			close: onClose,
		};
	};
	const ctx = { ...ctxOf(pi), setTimeout: (fn: () => void) => { retries.push(fn); return 0; } };
	ctx.sessionManager.getSessionId = () => session;
	const b = bridge(pi, { env: { CATALY_LAUNCH: "token" }, connect, uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	if (mode === "offline") disconnect?.();
	session = "unrelated";
	await pi.emit("session_switch", { reason: "resume" }, ctx);
	await b.toolsActive;
	expect([b.role, b.key, b.wire]).toEqual(["none", undefined, undefined]);
	expect(pi.active()).toEqual(["read", "bash"]);
	for (const retry of retries) retry();
	expect(connections).toBe(1);
	await expect(pi.tools[0].execute("after-lost-switch", {}, undefined, undefined, ctx)).rejects.toThrow("not available");
});

test.each(["lead", "lane"].flatMap(role => ["new", "fork", "session_branch"].flatMap(reason =>
	["offline", "disconnect", "timeout"].map(mode => [role, reason, mode] as const))))(
"a lost continuation reply is replayed before buffered events (%s/%s/%s)", async (role, reason, mode) => {
	const pi = fakePi(), sent: any[] = [], retries: (() => void)[] = [];
	const recovered = Promise.withResolvers<void>();
	let session = "s1", connections = 0, disconnect = () => {};
	let b: Bridge;
	const welcome = { role, tern: true,
		tools: [{ name: `cataly_${role}`, parameters: { type: "object" } }] };
	const connect: Deps["connect"] = async (_path, onLine, onClose) => {
		const connection = ++connections;
		disconnect = onClose;
		return {
			write(line) {
				const msg = JSON.parse(line);
				sent.push({ ...msg, connection });
				if (msg.method === "bridge.hello" || (msg.method === "bridge.switch" && connection > 1))
					queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok: { ...welcome, key: `key-${connection}` } })));
				else if (msg.method === "bridge.switch") {
					if (mode === "timeout") queueMicrotask(() => b.pending.get(msg.id)?.(undefined));
					else onClose();
				}
				if (connection > 1 && msg.method === "bridge.event" && msg.params.kind === "snapshot") recovered.resolve();
			},
			close: onClose,
		};
	};
	const ctx = { ...ctxOf(pi), setTimeout: (fn: () => void) => { retries.push(fn); return 0; } };
	ctx.sessionManager.getSessionId = () => session;
	ctx.sessionManager.getSessionFile = () => `/s/${session}.jsonl`;
	b = bridge(pi, { env: { CATALY_LAUNCH: "token" }, connect, uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	if (mode === "offline") disconnect();
	session = "continued";
	pi.entries.length = 0; // The new branch has no marker until its switch is accepted.
	await pi.emit(reason === "session_branch" ? reason : "session_switch", { reason }, ctx);
	await b.toolsActive;
	expect([b.role, b.key, b.wire]).toEqual([role, "key-1", undefined]);
	expect(pi.active()).toContain(`cataly_${role}`);
	b.event("while-offline");
	expect(retries.length).toBeGreaterThan(0);
	retries.shift()?.();
	await recovered.promise;
	await b.toolsActive;
	const replay = sent.filter(m => m.connection === 2);
	expect(replay[0].params).toMatchObject({ key: "key-1", session, continuation: reason });
	expect(replay[1]).toMatchObject({ method: "bridge.switch", params: { session, file: "/s/continued.jsonl", reason } });
	expect(replay.slice(2).some(m => m.params.kind === "while-offline")).toBe(true);
	expect([b.role, b.key]).toEqual([role, "key-2"]);
	expect(pi.entries.some(e => e.customType === "cataly")).toBe(true);
});

test("a replayed continuation whose reply is lost again keeps reconnecting", async () => {
	const pi = fakePi(), retries: (() => void)[] = [];
	const recovered = Promise.withResolvers<void>();
	let session = "s1", connections = 0;
	const welcome = { role: "lead", tools: [{ name: "cataly_lead", parameters: { type: "object" } }] };
	// The first switch and the second connection's replayed switch both lose their reply.
	const connect: Deps["connect"] = async (_path, onLine, onClose) => {
		const connection = ++connections;
		return {
			write(line) {
				const msg = JSON.parse(line);
				if (msg.method === "bridge.hello" || (msg.method === "bridge.switch" && connection > 2))
					queueMicrotask(() => onLine(JSON.stringify({ id: msg.id, ok: { ...welcome, key: `key-${connection}` } })));
				else if (msg.method === "bridge.switch") onClose();
				if (connection > 2 && msg.method === "bridge.event" && msg.params.kind === "snapshot") recovered.resolve();
			},
			close: onClose,
		};
	};
	const ctx = { ...ctxOf(pi), setTimeout: (fn: () => void) => { retries.push(fn); return 0; } };
	ctx.sessionManager.getSessionId = () => session;
	ctx.sessionManager.getSessionFile = () => `/s/${session}.jsonl`;
	const b = bridge(pi, { env: { CATALY_LAUNCH: "token" }, connect, uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	session = "continued";
	await pi.emit("session_switch", { reason: "new" }, ctx);
	expect(retries.length).toBe(1);
	retries.length = 0;
	await b.connect(); // The scheduled retry, awaited to its end.
	expect([connections, b.connecting, retries.length]).toEqual([2, false, 1]);
	retries.shift()?.();
	await recovered.promise;
	expect([connections, b.role, b.key]).toEqual([3, "lead", "key-3"]);
});

test("events are buffered while disconnected, oldest dropped first", () => {
	const pi = fakePi();
	const b = bridge(pi, { env: {}, connect: fakeHub("lead", [], { n: 0 }), uid: () => 1 });
	for (let i = 0; i < 1_005; i++) b.event("turn_end");
	expect(b.queue.length).toBe(1_000);
	expect(b.dropped).toBe(5);
});

test("the offline event budget counts UTF-8 bytes and replays the newest suffix", async () => {
	const pi = fakePi(), sent: any[] = [];
	const b = bridge(pi, { env: { CATALY_LAUNCH: "tok" }, connect: fakeHub("lead", sent, { n: 0 }), uid: () => 1 });
	const ctx = { ...ctxOf(pi), setTimeout: () => 0 };
	await pi.emit("session_start", {}, ctx);
	b.closed();
	sent.length = 0;
	const text = "한글".repeat(300); // 1,800 UTF-8 bytes, within the 2 KiB message preview cap.
	const fields = { role: "assistant", text, truncated: false, stop: "stop" };
	const total = 600, limit = 1 << 20;
	for (let i = 0; i < total; i++)
		await pi.emit("message_end", { message: { role: "assistant", content: [{ type: "text", text }], stopReason: "stop" } }, ctx);

	// Compute the largest suffix that fits using the encoded size of each complete line.
	const encoder = new TextEncoder();
	const expected: string[] = [];
	let bytes = 0;
	for (let seq = total; seq > 0; seq--) {
		const line = b.line("bridge.event", { seq, session: b.session, kind: "message_end", ...fields });
		const size = encoder.encode(line).byteLength;
		if (bytes + size > limit) break;
		expected.unshift(line);
		bytes += size;
	}
	expect(b.queue.reduce((sum, line) => sum + encoder.encode(line).byteLength, 0)).toBeLessThanOrEqual(limit);
	expect(b.queue).toEqual(expected);
	expect(b.queued).toBe(bytes);
	expect(b.dropped).toBe(total - expected.length);

	await b.connect();
	const replay = sent.filter(m => m.method === "bridge.event");
	expect(replay[0].params).toMatchObject({ kind: "snapshot", last_seq: total });
	expect(replay.slice(1, -1)).toEqual(expected.map(line => JSON.parse(line)));
	expect(replay.at(-1)?.params).toMatchObject({ kind: "dropped", count: total - expected.length });
	expect([b.queue.length, b.queued, b.dropped]).toEqual([0, 0, 0]);
});

test("the socket path follows the hub's rule", () => {
	const path = (env: Deps["env"], platform: NodeJS.Platform) =>
		socketPath({ env, connect: fakeHub("x", [], { n: 0 }), uid: () => 7 }, platform);
	for (const platform of ["linux", "darwin"] as const) {
		const fallback = "/tmp/cataly-7/hub.sock";
		expect(path({}, platform)).toBe(fallback);
		expect(path({ XDG_RUNTIME_DIR: "relative" }, platform)).toBe(fallback);
		expect(path({ CATALY_SOCKET: "relative", XDG_RUNTIME_DIR: "/run/user/1/" }, platform)).toBe("/run/user/1/cataly/hub.sock");
		expect(path({ CATALY_SOCKET: "/explicit.sock", XDG_RUNTIME_DIR: "/run" }, platform)).toBe("/explicit.sock");
		const max = platform === "darwin" ? 103 : 107;
		const prefix = "/한";
		const dir = prefix + "a".repeat(max - Buffer.byteLength(`${prefix}/cataly/hub.sock`));
		expect(path({ XDG_RUNTIME_DIR: dir }, platform)).toBe(`${dir}/cataly/hub.sock`);
		expect(path({ XDG_RUNTIME_DIR: dir + "a" }, platform)).toBe(fallback);
	}
	expect(path({ XDG_RUNTIME_DIR: "C:\\ignored" }, "win32")).toBe("");
	expect(path({ CATALY_SOCKET: "C:\\한글\\hub.sock" }, "win32")).toBe("C:\\한글\\hub.sock");
});

test("a lane gets its tool, its shell veto fails closed, and the model barrier allows only the pin or the announced fallback", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	const wires: { close?: () => void } = {};
	const aborts = { n: 0 };
	bridge(pi, { env: { CATALY_LAUNCH: "lane-token" }, connect: laneHub(sent, wires), uid: () => 1 });
	const model = { provider: "fake", id: "primary" };
	const ctx = laneCtx(pi, model, aborts);
	await pi.emit("session_start", {}, ctx);
	expect(pi.tools.map(t => t.name)).toEqual(["cataly_work"]);
	expect(pi.handlers.has("tool_call")).toBe(true);
	// Shell rules: the hub decides; a denied command is blocked with the hub's reason.
	expect(await pi.emit("tool_call", { toolName: "bash", toolCallId: "c1", input: { command: "ls" } }, ctx)).toBeUndefined();
	const denied = await pi.emit("tool_call", { toolName: "bash", toolCallId: "c2", input: { command: "git push" } }, ctx);
	expect(denied).toEqual({ block: true, reason: "Blocked by shell rule 1 (command sha256 ab)" });
	expect(sent.filter(m => m.method === "bridge.shell").length).toBe(2);
	const malformed = await pi.emit("tool_call", { toolName: "bash", toolCallId: "c3", input: {} }, ctx);
	expect(malformed.block).toBe(true);
	// A subagent spawn is refused while the session is not on disk (EXT req. 34); the hub judges it.
	const spawn = await pi.emit("tool_call", { toolName: "task", toolCallId: "c4", input: {} }, ctx);
	expect(spawn.block).toBe(true);
	expect(sent.findLast(m => m.method === "bridge.shell").params).toMatchObject({ tool: "task", saved: false });
	// Other tools pay no round trip (EXT req. 35).
	const before = sent.length;
	expect(await pi.emit("tool_call", { toolName: "read", toolCallId: "c6", input: {} }, ctx)).toBeUndefined();
	expect(sent.length).toBe(before);
	// Model barrier: the hub judges the facts; a hold aborts the turn, the announced fallback passes.
	await pi.emit("turn_start", {}, ctx);
	expect(aborts.n).toBe(0);
	model.id = "other";
	await pi.emit("turn_start", {}, ctx);
	expect(aborts.n).toBe(1);
	expect(sent.findLast(m => m.method === "bridge.model").params).toMatchObject({ model: "fake/other", fallback: "" });
	await pi.emit("retry_fallback_applied", { to: "fake/other" }, ctx);
	await pi.emit("before_agent_start", { systemPrompt: ["BASE"] }, ctx);
	expect(aborts.n).toBe(1);
});

test("a verdict waits for a dropped connection to come back, and names the lost connection when it does not (check 7)", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	const wires: { close?: () => void } = {};
	const aborts = { n: 0 };
	const hub = laneHub(sent, wires);
	let down = false;
	const connect: Deps["connect"] = (...args) => (down ? Promise.reject(new Error("hub down")) : hub(...args));
	bridge(pi, { env: { CATALY_LAUNCH: "lane-token" }, connect, uid: () => 1 });
	const notes: string[] = [];
	// The reconnect comes 20 ms after the drop instead of the first one-second backoff.
	const ctx = { ...laneCtx(pi, { provider: "fake", id: "primary" }, aborts),
		setTimeout: (fn: () => void) => setTimeout(fn, 20), ui: { notify: (text: string) => notes.push(text), setStatus() {} } };
	await pi.emit("session_start", {}, ctx);
	const hellos = () => sent.filter(m => m.method === "bridge.hello").length;
	// The connection drops between two calls: the command and the turn are judged on the new connection.
	wires.close?.();
	expect(await pi.emit("tool_call", { toolName: "bash", toolCallId: "c1", input: { command: "ls" } }, ctx)).toBeUndefined();
	expect(hellos()).toBe(2);
	wires.close?.();
	await pi.emit("turn_start", {}, ctx);
	expect([hellos(), aborts.n]).toEqual([3, 0]);
	// The hub stays unreachable past the wait: still fail closed, with the real reason.
	down = true;
	wires.close?.();
	const real = Date.now;
	const blocked = pi.emit("tool_call", { toolName: "bash", toolCallId: "c2", input: { command: "ls" } }, ctx);
	const stopped = pi.emit("turn_start", {}, ctx);
	// Both waits took their deadline before this line; the clock then passes it without a real five seconds.
	const now = spyOn(Date, "now").mockImplementation(() => real() + 60_000);
	try {
		expect(await blocked).toEqual({ block: true, reason: expect.stringMatching(
			/^No command ran: the connection to Cataly is down and did not come back within 5 s \(reconnect attempt \d+\)\. Nothing was started; try the command again\.$/) });
		await stopped;
	} finally {
		now.mockRestore();
	}
	expect(aborts.n).toBe(1);
	expect(notes.some(note => note.startsWith("Turn stopped: the connection to Cataly is down and did not come back within 5 s"))).toBe(true);
	expect(sent.filter(m => m.method === "bridge.shell").length).toBe(1);
});

test("an answered ping keeps a connection through a long turn without tool calls; silence still closes it", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	const ticks: (() => void)[] = [];
	let [closes, pong] = [0, true];
	const hub = laneHub(sent, {});
	const connect: Deps["connect"] = async (path, onLine, onClose) => {
		const wire = await hub(path, onLine, onClose);
		return { write(line) {
			wire.write(line);
			// As the hub answers a ping: an empty answer to its ID.
			if (pong && JSON.parse(line).method === "bridge.ping") onLine(JSON.stringify({ v: 1, id: 0, ok: {} }));
		}, close: () => void (closes += 1) };
	};
	bridge(pi, { env: { CATALY_LAUNCH: "lane-token" }, connect, uid: () => 1 });
	const ctx = { ...ctxOf(pi), setInterval: (fn: () => void) => (ticks.push(fn), 0) };
	await pi.emit("session_start", {}, ctx);
	const real = Date.now;
	let ahead = 0;
	const now = spyOn(Date, "now").mockImplementation(() => real() + ahead);
	try {
		// Two minutes of generation: only the 15 s heartbeat touches the connection.
		for (let i = 0; i < 8; i++) {
			ahead += 15_000;
			for (const tick of ticks) tick();
			await Bun.sleep(0); // The ping leaves once the memory watermark resolves.
		}
		expect(closes).toBe(0);
		expect(sent.filter(m => m.method === "bridge.ping").length).toBe(8);
		// A hub that stops answering is a dead connection after the silence window.
		pong = false;
		for (let i = 0; i < 4; i++) {
			ahead += 15_000;
			for (const tick of ticks) tick();
			await Bun.sleep(0);
		}
		expect(closes).toBe(1);
	} finally {
		now.mockRestore();
	}
});

/** A fake hub for a terminal session: accepts with `tern`, mirrors forms, and lets a test send commands; `first` comes in
 * the same read as the hello answer, as from a hub that queued it while answering. */
function ternHub(sent: any[], hub: { push?: (cmd: any) => void }, first?: Record<string, unknown>, tools: unknown[] = []): Deps["connect"] {
	return async (_path, onLine): Promise<Wire> => {
		hub.push = cmd => onLine(JSON.stringify({ v: 1, id: 0, item: { cmd } }));
		return {
			write(line: string) {
				const msg = JSON.parse(line);
				sent.push(msg);
				const reply = (ok: unknown, after = () => {}) => queueMicrotask(() => (onLine(JSON.stringify({ v: 1, id: msg.id, ok })), after()));
				if (msg.method === "bridge.hello") reply({ role: "lead", key: "k3", tools, tern: true }, () => first && hub.push?.(first));
				if (msg.method === "bridge.switch") reply({ role: "lead", key: "k3", tools, tern: true });
				if (msg.method === "bridge.form") reply({ mirrored: true });
			},
			close() {},
		};
	};
}

/** The fake catalog models literal IDs, routes, and the stock resolver's permissive fallback. */
const CATALOG = ["fake/primary", "fake/second", "fake/glm:high", "ollama/qwen:14b", "openrouter/base",
	"openrouter/literal@upstream", "openrouter/vendor/model", "fake/routed", "custom/routed"];
type CatalogModel = {
	readonly provider: string;
	readonly id: string;
	readonly baseUrl?: string;
	readonly compat?: { readonly openRouterRouting: { readonly only: readonly string[] } };
};
function catalogModel(s: string): CatalogModel {
	const slash = s.indexOf("/");
	if (s === "custom/routed") return { provider: "custom", id: "routed", baseUrl: "https://openrouter.ai/api/v1",
		compat: { openRouterRouting: { only: ["cerebras"] } } };
	return { provider: s.slice(0, slash), id: s.slice(slash + 1) };
}
function catalogResolve(spec: string): CatalogModel | undefined {
	if (spec === "fake/throw") throw new Error("registry offline");
	const hit = (s: string) => CATALOG.includes(s) ? catalogModel(s) : undefined;
	if (spec === "fake/alias") return hit("fake/second");
	if (spec === "fake/discovered") return catalogModel(spec);
	const base = spec.slice(0, spec.lastIndexOf(":"));
	if (base === "vendor/model") return hit("openrouter/vendor/model");
	if (spec === "openrouter/base@wrong") return { ...catalogModel("openrouter/base"), compat: { openRouterRouting: { only: ["first"] } } };
	if (spec === "openrouter/base@second") return { ...catalogModel("openrouter/base"), compat: { openRouterRouting: { only: ["second"] } } };
	if (spec === "custom/routed@other") return { ...catalogModel("custom/routed"), compat: { openRouterRouting: { only: ["other"] } } };
	return hit(spec) ?? (spec.includes(":") ? catalogResolve(base) : undefined);
}

function ternCtx(pi: ReturnType<typeof fakePi>, state: { idle: boolean; aborts: number; shutdowns: number; goal: string; objective?: string }) {
	return {
		...ctxOf(pi),
		mode: "tui",
		isIdle: () => state.idle,
		abort: () => (state.aborts += 1),
		shutdown: () => (state.shutdowns += 1),
		models: { current: () => catalogModel("fake/primary"), list: () => CATALOG.map(catalogModel), resolve: catalogResolve },
		// As stock OMP 19.1.1: a mode change is refused while a turn runs.
		sessionModes: {
			getState: () => ({ goal: { status: state.goal, objective: state.objective } }),
			set: async (r: { action: string; objective?: string }) => {
				if (!state.idle) return { ok: false, code: "busy", message: "The session is busy with a turn" };
				state.goal = r.action === "pause" ? "paused" : "active";
				if (r.action === "enter") state.objective = r.objective;
				return { ok: true, changed: true };
			},
		},
	};
}

const settle = () => new Promise(r => setTimeout(r, 5));
const replies = (sent: any[]) => sent.filter(m => m.method === "bridge.reply").map(m => m.params);

test("a terminal session takes deliveries, steer, interrupt, model, goal and shutdown from the hub (check 2)", async () => {
	const pi: any = fakePi();
	const calls: any[] = [];
	pi.sendMessage = async (m: any, o: any) => void calls.push(["message", m, o]);
	pi.sendUserMessage = async (t: string, o: any) => void calls.push(["user", t, o]);
	let model = catalogModel("fake/primary");
	pi.setModel = async (m: CatalogModel) => { model = m; calls.push(["model", m]); return true; };
	pi.setThinkingLevel = (l: string) => void calls.push(["thinking", l]);
	const sent: any[] = [];
	const hub: { push?: (cmd: any) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "active" };
	const b = bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	const context = ternCtx(pi, state);
	await pi.emit("session_start", {}, { ...context, models: { ...context.models, current: () => model } });
	expect(b.tern).toBe(true);
	expect(sent[0].params).toMatchObject({ idle: true, model: "fake/primary", goal: { status: "active" } });
	const push = (cmd: any) => hub.push?.({ session: "s1", ...cmd });
	push({ n: 1, op: "deliver", id: "d1", text: "[cataly:d1] hi", mode: "wake" });
	push({ n: 2, op: "deliver", id: "d1", text: "[cataly:d1] hi", mode: "wake" });
	push({ n: 3, op: "deliver", id: "d1", text: "other", mode: "wake" });
	push({ n: 4, op: "deliver", id: "d2", text: "steer me", mode: "steer" });
	push({ n: 5, op: "interrupt" });
	push({ n: 6, op: "model", model: "fake/second:high", file: "/s/s1.jsonl", provider: "fake", id: "second", upstream: null, thinking: "high" });
	push({ n: 7, op: "goal", action: "pause" });
	push({ n: 8, op: "deliver", id: "d3", text: "x", mode: "wake", session: "elsewhere" });
	await settle();
	state.idle = false;
	push({ n: 9, op: "deliver", id: "d4", text: "steer now", mode: "steer" });
	push({ n: 10, op: "shutdown" });
	push({ n: 11, op: "interrupt" });
	push({ n: 12, op: "shutdown", force: true });
	push({ n: 13, op: "goal", action: "enter", objective: "Do it" });
	await settle();
	state.idle = true;
	push({ n: 14, op: "goal", action: "enter", objective: "Do it" });
	await settle();
	const r = replies(sent);
	expect(r.map(x => x.n)).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]);
	expect(r[12].refused).toBe("busy: The session is busy with a turn");
	expect(r[13]).toMatchObject({ goal: { status: "active", objective: "Do it" } });
	expect(r[0]).toEqual({ n: 1, sent: true });
	expect(r[1]).toEqual({ n: 2, sent: true });
	expect(r[2].refused).toContain("other text");
	expect(r[3].refused).toBe("no running turn to steer");
	expect(r[4]).toMatchObject({ idle: true });
	expect(r[5]).toMatchObject({ n: 6, model: "fake/second" });
	expect(r[6]).toMatchObject({ goal: { status: "paused" } });
	expect(r[7]).toEqual({ n: 8, refused: "not current" });
	expect(r[8]).toEqual({ n: 9, sent: true });
	expect(r[9].refused).toContain("busy");
	expect(state.aborts).toBe(1);
	expect(state.shutdowns).toBe(1);
	expect(calls.filter(c => c[0] === "message").length).toBe(1);
	expect(calls[0][1]).toMatchObject({ customType: "cataly-delivery", content: "[cataly:d1] hi", details: { delivery: "d1" } });
	expect(calls[0][2]).toEqual({ triggerTurn: true, deliverAs: "followUp" });
	expect(calls.find(c => c[0] === "user")).toEqual(["user", "steer now", { deliverAs: "steer" }]);
	expect(calls.find(c => c[0] === "model")[1]).toEqual({ provider: "fake", id: "second" });
	// The delivered custom message reports its delivery ID and file as the receipt (EXT req. 27).
	const ctx = ternCtx(pi, state);
	await pi.emit("message_end", { message: { role: "custom", display: true, content: "[cataly:d1] hi", details: { delivery: "d1" } } }, ctx);
	expect(sent.findLast(m => m.params?.kind === "message_end").params).toMatchObject({ delivery: "d1", file: "/s/s1.jsonl" });
});

test("guarded Tern resume only reaches OMP for the selected idle paused conversation", async () => {
	const pi = fakePi();
	const sent: any[] = [];
	const hub: { push?: (cmd: unknown) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "paused" };
	const ctx = ternCtx(pi, state);
	const set = spyOn(ctx.sessionModes, "set");
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	const resume = async (n: number, file = "/s/s1.jsonl", session = "s1") => {
		hub.push?.({ n, op: "resume_paused_goal", session, file });
		await settle();
		return replies(sent).find(reply => reply.n === n);
	};
	expect(await resume(1, "/s/other.jsonl")).toHaveProperty("refused");
	expect(await resume(2, "/s/s1.jsonl", "other")).toHaveProperty("refused");
	state.idle = false;
	expect(await resume(3)).toHaveProperty("refused");
	state.idle = true;
	state.goal = "budget-limited";
	expect(await resume(4)).toHaveProperty("refused");
	expect(set).toHaveBeenCalledTimes(0);
	state.goal = "paused";
	expect(await resume(5)).toMatchObject({ goal: { status: "active" } });
	expect(set).toHaveBeenCalledTimes(1);
	expect(set).toHaveBeenCalledWith({ mode: "goal", action: "resume", objective: undefined });
});

test("the state answer says whether OMP still runs or owes delivery of background work", async () => {
	const pi: any = fakePi();
	const sent: any[] = [];
	const hub: { push?: (cmd: any) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "active" };
	let running: any[] = [{ id: "j1", state: "running" }];
	let delivery = { queued: 0, delivering: false, pendingJobIds: [] as string[] };
	const ctx: any = { ...ternCtx(pi, state),
		getAsyncJobSnapshot: () => ({ running, recent: [], delivery }) };
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	expect(sent[0].params).toMatchObject({ async_pending: true });
	hub.push?.({ n: 1, session: "s1", file: "/s/s1.jsonl", op: "state" });
	await settle();
	expect(replies(sent).pop()).toMatchObject({ async_pending: true });
	// A finished job still owed to the model counts as pending.
	running = [];
	delivery = { queued: 1, delivering: false, pendingJobIds: ["j1"] };
	hub.push?.({ n: 2, session: "s1", file: "/s/s1.jsonl", op: "state" });
	await settle();
	expect(replies(sent).pop()).toMatchObject({ async_pending: true });
	delivery = { queued: 0, delivering: false, pendingJobIds: [] };
	hub.push?.({ n: 3, session: "s1", file: "/s/s1.jsonl", op: "state" });
	await settle();
	expect(replies(sent).pop()).toMatchObject({ async_pending: false });
});

test("an OMP without the job snapshot reports no async_pending, so the hub keeps its own record", async () => {
	const pi: any = fakePi();
	const sent: any[] = [];
	const hub: { push?: (cmd: any) => void } = {};
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	await pi.emit("session_start", {}, ternCtx(pi, { idle: true, aborts: 0, shutdowns: 0, goal: "active" }));
	hub.push?.({ n: 1, session: "s1", file: "/s/s1.jsonl", op: "state" });
	await settle();
	const out = replies(sent).pop();
	expect(out).toMatchObject({ idle: true });
	expect(out).not.toHaveProperty("async_pending");
});

test("a command in the same read as the hello answer runs once the answer is applied", async () => {
	const pi = fakePi();
	const sent: unknown[] = [];
	const hub: { push?: (cmd: unknown) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "inactive" };
	const first = { n: 1, session: "s1", op: "goal", action: "enter", objective: "Do it" };
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub, first), uid: () => 1 });
	await pi.emit("session_start", {}, ternCtx(pi, state));
	await settle();
	expect(replies(sent)).toMatchObject([{ n: 1, goal: { status: "active", objective: "Do it" } }]);
});

test("a goal entered right after the hello keeps the bridge tool: commands wait for its activation", async () => {
	const pi = fakePi();
	// As stock OMP's TUI: activation settles later, and entering goal mode reads the enabled tools, awaits, then sets them.
	const set = pi.setActiveTools;
	const activation = Promise.withResolvers<void>();
	pi.setActiveTools = (names: string[]) => activation.promise.then(() => set(names));
	const sent: unknown[] = [];
	const hub: { push?: (cmd: unknown) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "inactive" };
	const ctx = ternCtx(pi, state);
	ctx.sessionModes.set = async () => {
		const enabled = pi.getActiveTools();
		await Promise.resolve();
		set([...enabled, "goal"]);
		state.goal = "active";
		return { ok: true, changed: true };
	};
	const first = { n: 1, session: "s1", op: "goal", action: "enter", objective: "Do it" };
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub, first, [{ name: "cataly_work" }]), uid: () => 1 });
	await pi.emit("session_start", {}, ctx);
	await settle();
	expect(replies(sent)).toEqual([]);
	activation.resolve();
	await settle();
	expect(replies(sent)).toMatchObject([{ n: 1, goal: { status: "active" } }]);
	expect(pi.active()).toEqual(["read", "bash", "cataly_work", "goal"]);
});

test("a user session switch is fenced: refused while a command runs, deliveries refused while it changes (check 2)", async () => {
	const pi: any = fakePi();
	const gate = Promise.withResolvers<void>();
	pi.sendMessage = async () => gate.promise;
	const sent: any[] = [];
	const hub: { push?: (cmd: any) => void } = {};
	const state = { idle: true, aborts: 0, shutdowns: 0, goal: "inactive" };
	const b = bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	const ctx = ternCtx(pi, state);
	await pi.emit("session_start", {}, ctx);
	hub.push?.({ n: 1, session: "s1", op: "deliver", id: "d1", text: "slow", mode: "wake" });
	await settle();
	expect(await pi.emit("session_before_switch", {}, ctx)).toEqual({ cancel: true });
	gate.resolve();
	await settle();
	expect(await pi.emit("session_before_switch", {}, ctx)).toBeUndefined();
	expect(b.changing).not.toBe(0);
	hub.push?.({ n: 2, session: "s1", op: "deliver", id: "d2", text: "now", mode: "wake" });
	await settle();
	expect(replies(sent).find(r => r.n === 2)).toEqual({ n: 2, refused: "not current" });
	await pi.emit("session_switch", {}, ctx);
	expect(b.changing).toBe(0);
	await pi.emit("session_clear", {}, ctx);
	expect(sent.some(m => m.params?.kind === "session_clear")).toBe(true);
});

test("a mirrored form takes the first answer and withdraws the other (check 4)", async () => {
	const pi: any = fakePi();
	const sent: any[] = [];
	const hub: { push?: (cmd: any) => void } = {};
	const state = { idle: false, aborts: 0, shutdowns: 0, goal: "inactive" };
	bridge(pi, { env: { CATALY_LAUNCH: "t" }, connect: ternHub(sent, hub), uid: () => 1 });
	let [aborted, shown]: [boolean, unknown] = [false, undefined];
	const ctx: any = ternCtx(pi, state);
	ctx.ui = {
		...ctx.ui,
		askDialog: (questions: unknown, o: { signal: AbortSignal }) => {
			shown = questions;
			const local = Promise.withResolvers<unknown>();
			o.signal.addEventListener("abort", () => ((aborted = true), local.resolve(undefined)));
			return local.promise;
		},
	};
	await pi.emit("session_start", {}, ctx);
	const input = { questions: [{ id: "q", question: "Color?", options: [{ label: "Red" }] }] };
	const pending = pi.emit("tool_call", { toolName: "ask", toolCallId: "f1", input }, ctx);
	await settle();
	expect(sent.find(m => m.method === "bridge.form").params).toMatchObject({ call: "f1", input });
	hub.push?.({ n: 1, op: "form", call: "f1", answer: { value: "Red" } });
	const result = await pending;
	expect(result.block).toBe(true);
	expect(result.reason).toContain('"Red"');
	expect(aborted).toBe(true);
	// Stock OMP's `ui.askDialog` takes the question list itself.
	expect(shown).toEqual(input.questions);
	expect(sent.find(m => m.params?.kind === "form_closed").params).toMatchObject({ call: "f1", by: "Discord" });
	hub.push?.({ n: 2, op: "form", call: "f1", answer: {} });
	expect(replies(sent).find(r => r.n === 2).refused).toContain("already answered");
});

type ThinkingEntry = { readonly id: string; readonly type: "thinking_level_change"; readonly thinkingLevel?: string; readonly configured?: string };
type JournalEntry = (ThinkingEntry | { readonly id: string; readonly type: "model_change"; readonly model: string; readonly resolvedModelIsFallback?: boolean })
	& { readonly parentId?: string | null };

/** A Tern session over the fake catalog whose thinking level the bridge reads and sets. */
async function modelSession({ connect = ternHub, hasThinkingEntry = true, effective = "medium", history, modelReadback }: {
	readonly connect?: typeof ternHub;
	readonly hasThinkingEntry?: boolean;
	readonly effective?: string;
	readonly history?: readonly JournalEntry[];
	readonly modelReadback?: CatalogModel;
} = {}) {
	const fake = fakePi();
	const calls: unknown[] = [];
	let level: string | undefined = effective;
	let current: CatalogModel = catalogModel("fake/primary");
	const initial = history ?? (hasThinkingEntry ? [{ id: "historical", type: "thinking_level_change", thinkingLevel: "medium", configured: "medium" }] as const : []);
	const entries: JournalEntry[] = initial.map((entry, index) => ({ ...entry, parentId: initial[index - 1]?.id ?? null }));
	let branch: readonly JournalEntry[] = entries;
	const pi = {
		...fake,
		getThinkingLevel: () => level,
		setThinkingLevel(configured: string) {
			level = configured === "auto" ? "medium" : configured;
			entries.push({ id: String(entries.length), parentId: entries.at(-1)?.id ?? null, type: "thinking_level_change", thinkingLevel: level, configured });
			calls.push(["thinking", configured]);
		},
		async setModel(model: CatalogModel) { current = modelReadback ?? model; calls.push(["model", model]); return true; },
	};
	const sent: Parameters<typeof ternHub>[0] = [];
	const hub: Parameters<typeof ternHub>[1] = {};
	bridge(pi as Parameters<typeof bridge>[0], { env: { CATALY_LAUNCH: "t" }, connect: connect(sent, hub), uid: () => 1 });
	const context = ternCtx(pi, { idle: true, aborts: 0, shutdowns: 0, goal: "inactive" });
	let session = "s1";
	const live = {
		...context,
		models: { ...context.models, current: () => current },
		sessionManager: { ...context.sessionManager, getSessionId: () => session, getSessionFile: () => `/s/${session}.jsonl`,
			getBranch: () => branch, getEntries: () => entries },
	};
	await pi.emit("session_start", {}, live);
	const ask = async (cmd: Record<string, unknown>) => {
		hub.push?.({ n: 1, session, file: `/s/${session}.jsonl`, ...cmd });
		await settle();
		const out = replies(sent).pop();
		sent.length = 0;
		return out;
	};
	const changeBranch = async (event: "tree" | "branch" | "resume") => {
		if (event === "tree") {
			branch = entries.slice(0, 1);
			await pi.emit("session_tree", {}, live);
		} else if (event === "branch") {
			await pi.emit("session_before_branch", {}, live);
			entries.splice(1);
			branch = entries;
			session = "s2";
			await pi.emit("session_branch", { reason: "branch" }, live);
		} else {
			session = "s3";
			level = "medium";
			await pi.emit("session_switch", { reason: "resume" }, live);
		}
	};
	return { ask, calls, hello: sent[0]?.params, changeBranch, selectThinking: (configured: string) => pi.setThinkingLevel(configured),
		setUnreportableEffort: () => { level = undefined; } };
}

const change = (model: string, provider: string, id: string, upstream: string | null = null, thinking: string | null = null) =>
	({ op: "model", model, provider, id, upstream, thinking });

test("the hello announces the model resolution version", async () => {
	expect((await modelSession()).hello).toMatchObject({ model_resolution_version: 2 });
});

test.each([
	["fake/second:missing:high", "fake", "second"],
	["fake/glm:high", "fake", "glm:high"],
	["ollama/qwen:14b", "ollama", "qwen:14b"],
	["fake/second:high", "fake", "second"],
])("model.resolve sends the OMP row of %s without applying the selection", async (selector, provider, id) => {
	const { ask, calls } = await modelSession();
	expect(await ask({ op: "model.resolve", selector, change: true })).toEqual({
		n: 1, model: "fake/primary", thinking: "medium", thinking_journal: { launch: true, saved_auto: false },
		model_resolution: { version: 2, provider, id, upstream: null, catalog_upstream: null, route_collision: false },
	});
	expect(calls).toEqual([]);
});

test("model proof reports the exact catalog row's route separately from a live routed selection", async () => {
	const { ask } = await modelSession();
	expect(await ask({ op: "model.resolve", selector: "custom/routed@other" })).toMatchObject({
		model: "fake/primary", model_resolution: { upstream: "other", catalog_upstream: "cerebras" },
	});
	expect(await ask(change("custom/routed@other", "custom", "routed", "other"))).toMatchObject({ model: "custom/routed", upstream: "other" });
	expect(await ask({ op: "state" })).toMatchObject({ model: "custom/routed", upstream: "other", thinking: "medium" });
	expect((await ask({ op: "model.resolve", selector: "fake/discovered" })).model_resolution).not.toHaveProperty("catalog_upstream");
});

test("terminal thinking evidence follows journal appends across tree and fork and resets on resume", async () => {
	const { ask, changeBranch, hello, selectThinking } = await modelSession({ effective: "high" });
	expect(hello).toMatchObject({ thinking: "high", thinking_journal: { launch: true, saved_auto: false } });
	selectThinking("auto");
	expect(await ask({ op: "state" })).toMatchObject({ thinking: "medium", thinking_journal: { changed_auto: true } });
	await changeBranch("tree");
	expect(await ask({ op: "state" })).toMatchObject({ thinking: "medium", thinking_journal: { changed_auto: true } });
	selectThinking("medium");
	expect(await ask({ op: "state" })).toMatchObject({ thinking: "medium", thinking_journal: { changed_auto: false } });
	selectThinking("auto");
	await changeBranch("branch");
	expect(await ask({ op: "state" })).toMatchObject({ session: "s2", thinking: "medium", thinking_journal: { changed_auto: true } });
	await changeBranch("resume");
	const resumed = await ask({ op: "state" });
	expect(resumed).toMatchObject({ session: "s3", thinking: "medium" });
	expect(resumed.thinking_journal).toEqual({ launch: false, saved_auto: false });
});

test("journal mode evidence survives when OMP cannot report the effective effort", async () => {
	const { ask, hello, selectThinking, setUnreportableEffort } = await modelSession({ hasThinkingEntry: false });
	expect(hello.thinking_journal).toEqual({ launch: true });
	for (const configured of ["auto", "medium"]) {
		selectThinking(configured);
		setUnreportableEffort();
		const out = await ask({ op: "state" });
		expect(out.thinking_journal).toEqual({ launch: true, changed_auto: configured === "auto" });
		expect(out).not.toHaveProperty("thinking");
	}
});

test("the bridge reports OMP's restored mode before a historical retry-fallback hop", async () => {
	const { hello } = await modelSession({ history: [
		{ id: "chosen", type: "thinking_level_change", thinkingLevel: "medium", configured: "auto" },
		{ id: "hop", type: "model_change", model: "fake/second", resolvedModelIsFallback: true },
		{ id: "hop-level", type: "thinking_level_change", thinkingLevel: "high", configured: "high" },
	] });
	expect(hello).toMatchObject({ thinking: "medium", thinking_journal: { saved_auto: true } });
});

test("model.resolve answers unverified, never a model, when OMP cannot resolve the selector", async () => {
	const { ask } = await modelSession();
	expect(await ask({ op: "model.resolve", selector: "fake/nothing:high" })).toEqual({ n: 1, model_unverified: "OMP does not know the model fake/nothing:high" });
	expect(await ask({ op: "model.resolve", selector: "fake/throw" })).toEqual({ n: 1, model_unverified: "OMP could not resolve the model fake/throw: registry offline" });
});

test("the model command passes the catalog object and the hub-proved effort separately", async () => {
	const { ask, calls } = await modelSession();
	expect(await ask(change("ollama/qwen:14b:xhigh", "ollama", "qwen:14b", null, "xhigh"))).toMatchObject({ model: "ollama/qwen:14b", thinking: "xhigh" });
	expect(calls).toEqual([["model", { provider: "ollama", id: "qwen:14b" }], ["thinking", "xhigh"]]);
	calls.length = 0;
	expect(await ask(change("fake/glm:high", "fake", "glm:high"))).toMatchObject({ model: "fake/glm:high" });
	expect(calls).toEqual([["model", { provider: "fake", id: "glm:high" }]]);
	calls.length = 0;
	expect(await ask(change("fake/nothing", "fake", "nothing"))).toHaveProperty("model_unverified", "OMP does not know the model fake/nothing");
	expect(calls).toEqual([]);
});

test("the model setter refuses a stale ID, route, or transcript expectation", async () => {
	const { ask, calls } = await modelSession();
	for (const stale of [change("fake/alias", "fake", "Second"), change("openrouter/base@second", "openrouter", "base", "first"),
		{ ...change("fake/second", "fake", "second"), file: "/s/copied.jsonl" }, { op: "model", model: "fake/second" }]) {
		expect(await ask(stale)).toHaveProperty("refused");
	}
	expect(calls).toEqual([]);
});

test("the model setter reports a divergent model and skips an effort write to it", async () => {
	const { ask, calls } = await modelSession({ modelReadback: catalogModel("fake/primary") });
	expect(await ask(change("fake/second:high", "fake", "second", null, "high"))).toMatchObject({ model: "fake/primary", thinking: "medium" });
	expect(calls).toEqual([["model", { provider: "fake", id: "second" }]]);
});

test("the model setter reports journaled auto and fixed mode even at one effective level", async () => {
	const { ask } = await modelSession();
	for (const requested of ["auto", "medium"]) {
		expect(await ask(change(`fake/second:${requested}`, "fake", "second", null, requested))).toMatchObject({
			model: "fake/second", thinking: "medium", thinking_journal: { changed_auto: requested === "auto" },
		});
	}
});

test("a session without Tern answers model.resolve and still takes no other command", async () => {
	const leadHub = (sent: any[], hub: { push?: (cmd: any) => void }): Deps["connect"] => async (_path, onLine): Promise<Wire> => {
		hub.push = cmd => onLine(JSON.stringify({ v: 1, id: 0, item: { cmd } }));
		return {
			write(line: string) {
				const msg = JSON.parse(line);
				sent.push(msg);
				if (msg.method === "bridge.hello") queueMicrotask(() => onLine(JSON.stringify({ v: 1, id: msg.id, ok: { role: "lead", key: "k4", tools: [] } })));
			},
			close() {},
		};
	};
	const { ask, calls } = await modelSession({ connect: leadHub });
	expect(await ask({ op: "model.resolve", selector: "fake/second:max" })).toMatchObject({ model_resolution: { version: 2, id: "second" } });
	expect(await ask(change("fake/second", "fake", "second"))).toBeUndefined();
	expect(calls).toEqual([]);
});

test("background jobs forward one terminal update and tool calls carry no step evidence", async () => {
	const pi = fakePi();
	const sent: { method: string; params: Record<string, unknown> }[] = [];
	bridge(pi, { env: { CATALY_LAUNCH: "tok", CATALY_SOCKET: "/x.sock" }, connect: fakeHub("lead", sent, { n: 0 }), uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	const update = (call: string, state: string) =>
		pi.emit("tool_execution_update", { toolCallId: call, toolName: "bash", partialResult: { details: { async: { state, jobId: `j-${call}` } } } }, ctx);
	for (const [call, state] of [["b1", "completed"], ["b2", "failed"]] as const) {
		await pi.emit("tool_execution_start", { toolCallId: call, toolName: "bash", args: { command: "cargo test" } }, ctx);
		await pi.emit("tool_execution_end", {
			toolCallId: call, toolName: "bash", isError: false,
			result: { content: [], details: { async: { state: "running", jobId: `j-${call}` } } },
		}, ctx);
		await update(call, "running");
		await update(call, state);
		await update(call, state);
		expect(sent.filter(m => m.params.kind === "tool_job_end" && m.params.call === call))
			.toMatchObject([{ params: { call, job: `j-${call}`, state } }]);
	}
	await update("never-started", "completed");
	expect(sent.filter(m => m.params.kind === "tool_job_end")).toHaveLength(2);
	await pi.tools[0].execute("report", { op: "report", text: "done" }, undefined, undefined, ctx);
	expect(sent.filter(m => m.method === "bridge.tool").at(-1)?.params).not.toHaveProperty("facts");
});

test("an answer still gets its per-op wait from a hub that serves the legacy tool name", async () => {
	const pi = fakePi();
	let answer: (() => void) | undefined;
	const connect: Deps["connect"] = async (_path, onLine) => ({
		write(line: string) {
			const msg = JSON.parse(line);
			const reply = (ok: unknown) => onLine(JSON.stringify({ v: 1, id: msg.id, ok }));
			if (msg.method === "bridge.hello")
				queueMicrotask(() => reply({ role: "lead", key: "k1", tools: [{ name: "cataly_lead", parameters: { type: "object" }, op_timeout_ms: { answer: 150_000 } }] }));
			if (msg.method === "bridge.tool") answer = () => reply({ text: `did ${msg.params.input.op}` });
		},
		close() {},
	});
	bridge(pi, { env: { CATALY_LAUNCH: "tok", CATALY_SOCKET: "/x.sock" }, connect, uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	// A fake clock: timers armed during the call fire if they end before the hub's answer at 6 s.
	const real = globalThis.setTimeout;
	const timers: [() => void, number][] = [];
	// The fake records timers instead of arming them, which the real signature cannot express.
	globalThis.setTimeout = ((fn: () => void, ms: number) => (timers.push([fn, ms]), 0)) as unknown as typeof setTimeout;
	try {
		const call = pi.tools[0].execute("call-a", { op: "answer", message: "discord:1/2", text: "hi" }, undefined, undefined, ctx);
		for (const [fn, ms] of timers) if (ms <= 6_000) fn();
		answer?.();
		expect((await call).content[0].text).toBe("did answer");
	} finally {
		globalThis.setTimeout = real;
	}
});

test("a call the hub does not answer in time names its call ID and the op that reads it back", async () => {
	const pi = fakePi();
	const connect: Deps["connect"] = async (_path, onLine) => ({
		write(line: string) {
			const msg = JSON.parse(line);
			const reply = (ok: unknown) => onLine(JSON.stringify({ v: 1, id: msg.id, ok }));
			const tools = [
				{ name: "cataly_lead", parameters: { type: "object" }, timeout_ms: 60_000, result_op: "call.result" },
				{ name: "cataly_work", parameters: { type: "object" } },
			];
			if (msg.method === "bridge.hello") queueMicrotask(() => reply({ role: "lead", key: "k1", tools }));
		},
		close() {},
	});
	bridge(pi, { env: { CATALY_LAUNCH: "tok", CATALY_SOCKET: "/x.sock" }, connect, uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	const real = globalThis.setTimeout;
	const timers: [() => void, number][] = [];
	// The fake records timers instead of arming them, which the real signature cannot express.
	globalThis.setTimeout = ((fn: () => void, ms: number) => (timers.push([fn, ms]), 0)) as unknown as typeof setTimeout;
	try {
		const late = async (index: number, call: string) => {
			const done = pi.tools[index].execute(call, { op: "work.open", key: "k" }, undefined, undefined, ctx).then(
				() => "answered",
				(e: Error) => e.message,
			);
			// The lead tool's call ends only by a timer of its own 60 s wait; the other tool keeps the default.
			for (const [fn, ms] of timers.splice(0)) if (ms >= 60_000 || index === 1) fn();
			return done;
		};
		const lead = await late(0, "toolu_slow");
		expect(lead).toBe(
			'Cataly did not answer within 60 s; the call may still be running or may be done. Do not repeat it: read its result with op call.result, call "toolu_slow".',
		);
		expect(await late(1, "toolu_other")).toBe(
			"Cataly did not answer in time: the call may still be running or may be done: check what it would change before repeating it.",
		);
	} finally {
		globalThis.setTimeout = real;
	}
});

test("a stopped turn ends a call the hub has not answered at once, naming the call and the op that reads it back", async () => {
	const pi = fakePi();
	const sent: string[] = [];
	const connect: Deps["connect"] = async (_path, onLine) => ({
		write(line: string) {
			const msg = JSON.parse(line);
			const tools = [{ name: "cataly_lead", parameters: { type: "object" }, timeout_ms: 60_000, result_op: "call.result" }];
			if (msg.method === "bridge.hello") queueMicrotask(() => onLine(JSON.stringify({ v: 1, id: msg.id, ok: { role: "lead", key: "k1", tools } })));
			if (msg.method === "bridge.tool") sent.push(msg.params.call);
		},
		close() {},
	});
	bridge(pi, { env: { CATALY_LAUNCH: "tok", CATALY_SOCKET: "/x.sock" }, connect, uid: () => 1 });
	const ctx = ctxOf(pi);
	await pi.emit("session_start", {}, ctx);
	const real = globalThis.setTimeout;
	// The 60 s wait is never armed: only the stop can end the call.
	globalThis.setTimeout = (() => 0) as unknown as typeof setTimeout;
	try {
		const stop = new AbortController();
		const done = pi.tools[0].execute("toolu_slow", { op: "work.open", key: "k" }, stop.signal, undefined, ctx).then(
			() => "answered",
			(e: Error) => e.message,
		);
		stop.abort();
		expect(await done).toBe(
			'Stopped before Cataly answered: the call may still be running or may be done. Do not repeat it: read its result with op call.result, call "toolu_slow".',
		);
		expect(sent).toEqual(["toolu_slow"]);
	} finally {
		globalThis.setTimeout = real;
	}
});
