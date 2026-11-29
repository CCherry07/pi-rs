import assert from "node:assert/strict";
import { test } from "node:test";

type RawCallback = (frame: Uint8Array) => Uint8Array | undefined;

function objectFrame(fields: ReadonlyArray<readonly [string, Uint8Array | string]>): Buffer {
	const chunks: Buffer[] = [Buffer.from("{")];
	fields.forEach(([name, value], index) => {
		if (index > 0) chunks.push(Buffer.from(","));
		chunks.push(Buffer.from(`${JSON.stringify(name)}:`));
		chunks.push(
			typeof value === "string"
				? Buffer.from(JSON.stringify(value))
				: Buffer.from(value.buffer, value.byteOffset, value.byteLength),
		);
	});
	chunks.push(Buffer.from("}"));
	return Buffer.concat(chunks);
}

function invokeBytes(frame: Uint8Array, callback: RawCallback): Buffer {
	const response = callback(new Uint8Array(frame.buffer, frame.byteOffset, frame.byteLength));
	return encodeCallbackResult(response);
}

function encodeCallbackResult(value: Uint8Array | null | undefined): Buffer {
	if (value === undefined) return Buffer.from("{}");
	return objectFrame([["value", value === null ? Buffer.from("null") : value]]);
}

function decodeCallbackResult(frame: Uint8Array): Uint8Array | undefined {
	const bytes = Buffer.from(frame.buffer, frame.byteOffset, frame.byteLength);
	if (bytes.equals(Buffer.from("{}"))) return undefined;
	const prefix = Buffer.from('{"value":');
	assert.ok(bytes.subarray(0, prefix.length).equals(prefix));
	assert.equal(bytes.at(-1), "}".charCodeAt(0));
	return bytes.subarray(prefix.length, -1);
}

test("golden raw frames stay byte-identical across the JavaScript boundary", () => {
	const input = Buffer.from('{"n":1e+02,"n":2,"escaped":"a\\\\nb"}');
	const context = Buffer.from('{"cwd":"\\\\/tmp","workspace":{"root":"/w"}}');
	const content = Buffer.from('[{"type":"text","text":"ok"}]');
	const details = Buffer.from('{"ordered":1,"ordered":2}');

	assert.equal(
		objectFrame([
			["input", input],
			["context", context],
		]).toString(),
		'{"input":{"n":1e+02,"n":2,"escaped":"a\\\\nb"},"context":{"cwd":"\\\\/tmp","workspace":{"root":"/w"}}}',
	);
	assert.equal(
		objectFrame([
			["context", context],
			["input", input],
		]).toString(),
		'{"context":{"cwd":"\\\\/tmp","workspace":{"root":"/w"}},"input":{"n":1e+02,"n":2,"escaped":"a\\\\nb"}}',
	);
	assert.equal(
		objectFrame([
			["type", "tool_call"],
			["toolCallId", "call-1"],
			["toolName", "raw_tool"],
			["input", input],
		]).toString(),
		'{"type":"tool_call","toolCallId":"call-1","toolName":"raw_tool","input":{"n":1e+02,"n":2,"escaped":"a\\\\nb"}}',
	);
	assert.equal(
		objectFrame([
			["content", content],
			["details", details],
		]).toString(),
		'{"content":[{"type":"text","text":"ok"}],"details":{"ordered":1,"ordered":2}}',
	);
	assert.equal(
		objectFrame([
			["type", "tool_result"],
			["toolCallId", "call-1"],
			["toolName", "raw_tool"],
			["input", input],
			["content", content],
			["details", details],
			["isError", Buffer.from("false")],
		]).toString(),
		'{"type":"tool_result","toolCallId":"call-1","toolName":"raw_tool","input":{"n":1e+02,"n":2,"escaped":"a\\\\nb"},"content":[{"type":"text","text":"ok"}],"details":{"ordered":1,"ordered":2},"isError":false}',
	);
	assert.equal(
		objectFrame([
			["type", "snapshotHooks"],
			["generationId", "gen-1"],
			["hook", "tool_call"],
		]).toString(),
		'{"type":"snapshotHooks","generationId":"gen-1","hook":"tool_call"}',
	);
	const invocation = objectFrame([
		["invocationId", "invoke-1"],
		["generationId", "gen-1"],
		["callbackId", "callback-1"],
		["kind", "tool"],
		["payload", input],
	]);
	assert.equal(
		objectFrame([
			["type", "invoke"],
			["invocation", invocation],
		]).toString(),
		'{"type":"invoke","invocation":{"invocationId":"invoke-1","generationId":"gen-1","callbackId":"callback-1","kind":"tool","payload":{"n":1e+02,"n":2,"escaped":"a\\\\nb"}}}',
	);
	const providerContext = Buffer.from(
		'{"pluginId":"extension","generation":7,"providerId":"openai","modelId":"gpt","cwd":"/w","workspace":{"root":"/w"}}',
	);
	const providerEvent = objectFrame([
		["type", "before_provider_request"],
		["payload", input],
	]);
	assert.equal(
		objectFrame([
			["hook", "before_provider_request"],
			["context", providerContext],
			["event", providerEvent],
		]).toString(),
		'{"hook":"before_provider_request","context":{"pluginId":"extension","generation":7,"providerId":"openai","modelId":"gpt","cwd":"/w","workspace":{"root":"/w"}},"event":{"type":"before_provider_request","payload":{"n":1e+02,"n":2,"escaped":"a\\\\nb"}}}',
	);
});

test("Buffer and Uint8Array fixture dispatch preserves exact callback bytes", () => {
	const request = Buffer.from(
		'{"type":"invoke","invocation":{"invocationId":"i","generationId":"g","callbackId":"c","kind":"tool","payload":{"duplicate":1e+02,"duplicate":2}}}',
	);
	let observed: Uint8Array | undefined;
	const response = invokeBytes(request, (frame) => {
		observed = frame;
		return Buffer.from('{ "escaped":"x\\\\ty" }');
	});
	assert.deepEqual(Buffer.from(observed ?? []), request);
	assert.equal(response.toString(), '{"value":{ "escaped":"x\\\\ty" }}');
	assert.equal(
		Buffer.from(decodeCallbackResult(response) ?? []).toString(),
		'{ "escaped":"x\\\\ty" }',
	);
});

test("JavaScript undefined is absent while JSON null remains present", () => {
	const absent = encodeCallbackResult(undefined);
	const presentNull = encodeCallbackResult(null);
	assert.equal(absent.toString(), "{}");
	assert.equal(invokeBytes(Buffer.from("{}"), () => undefined).toString(), "{}");
	assert.equal(presentNull.toString(), '{"value":null}');
	assert.equal(decodeCallbackResult(absent), undefined);
	assert.equal(Buffer.from(decodeCallbackResult(presentNull) ?? []).toString(), "null");
	assert.equal(
		encodeCallbackResult(Buffer.from('{"value":null}')).toString(),
		'{"value":{"value":null}}',
	);
});
