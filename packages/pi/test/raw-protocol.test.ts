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

function invalidCallbackResult(reason: string): never {
	throw new Error(`invalid callback result: ${reason}`);
}

function isJsonWhitespace(byte: number | undefined): boolean {
	return byte === 0x20 || byte === 0x09 || byte === 0x0a || byte === 0x0d;
}

function skipJsonWhitespace(bytes: Buffer, start: number): number {
	let cursor = start;
	while (isJsonWhitespace(bytes[cursor])) cursor += 1;
	return cursor;
}

function hexDigit(byte: number | undefined): number {
	if (byte !== undefined && byte >= 0x30 && byte <= 0x39) return byte - 0x30;
	if (byte !== undefined && byte >= 0x41 && byte <= 0x46) return byte - 0x41 + 10;
	if (byte !== undefined && byte >= 0x61 && byte <= 0x66) return byte - 0x61 + 10;
	return invalidCallbackResult("invalid unicode escape");
}

function scanJsonString(
	bytes: Buffer,
	start: number,
): { end: number; isValueName: boolean } {
	if (bytes[start] !== 0x22) return invalidCallbackResult("expected object member name");
	const expected = "value";
	let expectedIndex = 0;
	let matches = true;
	let cursor = start + 1;
	const consume = (codeUnit: number): void => {
		if (expected.charCodeAt(expectedIndex) !== codeUnit) matches = false;
		expectedIndex += 1;
	};

	while (cursor < bytes.length) {
		const byte = bytes[cursor];
		if (byte === 0x22) {
			return {
				end: cursor + 1,
				isValueName: matches && expectedIndex === expected.length,
			};
		}
		if (byte === undefined || byte < 0x20) {
			return invalidCallbackResult("invalid string token");
		}
		if (byte !== 0x5c) {
			if (byte < 0x80) {
				consume(byte);
				cursor += 1;
				continue;
			}
			matches = false;
			const width = byte < 0xe0 ? 2 : byte < 0xf0 ? 3 : 4;
			for (let offset = 1; offset < width; offset += 1) {
				const continuation = bytes[cursor + offset];
				if (continuation === undefined || (continuation & 0xc0) !== 0x80) {
					return invalidCallbackResult("invalid UTF-8 member name");
				}
			}
			expectedIndex += 1;
			cursor += width;
			continue;
		}

		const escaped = bytes[cursor + 1];
		if (escaped === undefined) return invalidCallbackResult("unterminated escape");
		if (escaped === 0x75) {
			let codeUnit = 0;
			for (let offset = 2; offset < 6; offset += 1) {
				codeUnit = codeUnit * 16 + hexDigit(bytes[cursor + offset]);
			}
			consume(codeUnit);
			cursor += 6;
			continue;
		}
		const simpleEscapes = new Map<number, number>([
			[0x22, 0x22],
			[0x5c, 0x5c],
			[0x2f, 0x2f],
			[0x62, 0x08],
			[0x66, 0x0c],
			[0x6e, 0x0a],
			[0x72, 0x0d],
			[0x74, 0x09],
		]);
		const codeUnit = simpleEscapes.get(escaped);
		if (codeUnit === undefined) return invalidCallbackResult("invalid string escape");
		consume(codeUnit);
		cursor += 2;
	}
	return invalidCallbackResult("unterminated string");
}

function scanJsonValue(bytes: Buffer, start: number): number {
	const first = bytes[start];
	if (first === 0x22) return scanJsonString(bytes, start).end;
	if (first === 0x7b || first === 0x5b) {
		const expectedClosers = [first === 0x7b ? 0x7d : 0x5d];
		let cursor = start + 1;
		while (cursor < bytes.length) {
			const byte = bytes[cursor];
			if (byte === 0x22) {
				cursor = scanJsonString(bytes, cursor).end;
				continue;
			}
			if (byte === 0x7b || byte === 0x5b) {
				expectedClosers.push(byte === 0x7b ? 0x7d : 0x5d);
				cursor += 1;
				continue;
			}
			if (byte === 0x7d || byte === 0x5d) {
				if (expectedClosers.pop() !== byte) {
					return invalidCallbackResult("mismatched value delimiter");
				}
				cursor += 1;
				if (expectedClosers.length === 0) return cursor;
				continue;
			}
			cursor += 1;
		}
		return invalidCallbackResult("unterminated composite value");
	}

	let cursor = start;
	while (
		cursor < bytes.length &&
		!isJsonWhitespace(bytes[cursor]) &&
		bytes[cursor] !== 0x2c &&
		bytes[cursor] !== 0x7d
	) {
		cursor += 1;
	}
	const token = bytes.toString("ascii", start, cursor);
	if (
		token !== "true" &&
		token !== "false" &&
		token !== "null" &&
		!/^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?$/.test(token)
	) {
		return invalidCallbackResult("invalid scalar value");
	}
	return cursor;
}

function decodeCallbackResult(frame: Uint8Array): Uint8Array | undefined {
	const bytes = Buffer.from(frame.buffer, frame.byteOffset, frame.byteLength);
	let cursor = skipJsonWhitespace(bytes, 0);
	if (bytes[cursor] !== 0x7b) return invalidCallbackResult("expected object");
	cursor = skipJsonWhitespace(bytes, cursor + 1);
	if (bytes[cursor] === 0x7d) {
		cursor = skipJsonWhitespace(bytes, cursor + 1);
		if (cursor !== bytes.length) return invalidCallbackResult("trailing bytes");
		return undefined;
	}

	let memberCount = 0;
	let valueCount = 0;
	let valueStart = 0;
	let valueEnd = 0;
	while (cursor < bytes.length) {
		const name = scanJsonString(bytes, cursor);
		cursor = skipJsonWhitespace(bytes, name.end);
		if (bytes[cursor] !== 0x3a) return invalidCallbackResult("expected colon");
		cursor = skipJsonWhitespace(bytes, cursor + 1);
		const start = cursor;
		const end = scanJsonValue(bytes, start);
		memberCount += 1;
		if (name.isValueName) {
			valueCount += 1;
			valueStart = start;
			valueEnd = end;
		}
		cursor = skipJsonWhitespace(bytes, end);
		if (bytes[cursor] === 0x2c) {
			cursor = skipJsonWhitespace(bytes, cursor + 1);
			continue;
		}
		if (bytes[cursor] !== 0x7d) return invalidCallbackResult("expected object end");
		cursor = skipJsonWhitespace(bytes, cursor + 1);
		if (cursor !== bytes.length) return invalidCallbackResult("trailing bytes");
		break;
	}

	if (memberCount !== 1 || valueCount !== 1) {
		return invalidCallbackResult("expected exactly one value member");
	}
	return bytes.subarray(valueStart, valueEnd);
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

test("callback result decoder rejects typo, extra, and duplicate value members", () => {
	for (const frame of [
		'{"vale":42}',
		'{"value":42,"extra":1}',
		'{"value":1,"value":2}',
	]) {
		assert.throws(
			() => decodeCallbackResult(Buffer.from(frame)),
			/callback result/,
			frame,
		);
	}
});

test("callback result decoder preserves whitespace and escaped value member names", () => {
	const whitespace = Buffer.from('{ \n "value" : { "raw" : 1e+02 } \t }');
	assert.equal(
		Buffer.from(decodeCallbackResult(whitespace) ?? []).toString(),
		'{ "raw" : 1e+02 }',
	);
	const escapedName = Buffer.from('{"va\\u006cue": 1e+02}');
	assert.equal(
		Buffer.from(decodeCallbackResult(escapedName) ?? []).toString(),
		"1e+02",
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
