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

const FATAL_UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });

function requireValidUtf8(bytes: Buffer): void {
	try {
		FATAL_UTF8_DECODER.decode(bytes);
	} catch {
		invalidCallbackResult("invalid UTF-8");
	}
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
	const consume = (scalar: number): void => {
		if (expected.charCodeAt(expectedIndex) !== scalar) matches = false;
		expectedIndex += 1;
	};
	const hexQuad = (offset: number): number => {
		let value = 0;
		for (let index = offset; index < offset + 4; index += 1) {
			value = value * 16 + hexDigit(bytes[index]);
		}
		return value;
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
			expectedIndex += 1;
			cursor += width;
			continue;
		}

		const escaped = bytes[cursor + 1];
		if (escaped === undefined) return invalidCallbackResult("unterminated escape");
		if (escaped === 0x75) {
			const first = hexQuad(cursor + 2);
			if (first >= 0xd800 && first <= 0xdbff) {
				if (bytes[cursor + 6] !== 0x5c || bytes[cursor + 7] !== 0x75) {
					return invalidCallbackResult("unpaired high surrogate escape");
				}
				const second = hexQuad(cursor + 8);
				if (second < 0xdc00 || second > 0xdfff) {
					return invalidCallbackResult("unpaired high surrogate escape");
				}
				consume(0x1_0000 + ((first - 0xd800) << 10) + (second - 0xdc00));
				cursor += 12;
				continue;
			}
			if (first >= 0xdc00 && first <= 0xdfff) {
				return invalidCallbackResult("unpaired low surrogate escape");
			}
			consume(first);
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
		const scalar = simpleEscapes.get(escaped);
		if (scalar === undefined) return invalidCallbackResult("invalid string escape");
		consume(scalar);
		cursor += 2;
	}
	return invalidCallbackResult("unterminated string");
}

function isJsonValueBoundary(byte: number | undefined): boolean {
	return (
		byte === undefined ||
		isJsonWhitespace(byte) ||
		byte === 0x2c ||
		byte === 0x5d ||
		byte === 0x7d
	);
}

function scanJsonLiteral(bytes: Buffer, start: number, literal: string): number {
	const token = Buffer.from(literal);
	const end = start + token.length;
	if (!bytes.subarray(start, end).equals(token) || !isJsonValueBoundary(bytes[end])) {
		return invalidCallbackResult("invalid literal value");
	}
	return end;
}

type JsonNumberState =
	| "start"
	| "minus"
	| "zero"
	| "integer"
	| "dot"
	| "fraction"
	| "exponent"
	| "exponentSign"
	| "exponentDigits";

function scanJsonNumber(bytes: Buffer, start: number): number {
	let state: JsonNumberState = "start";
	let cursor = start;
	while (!isJsonValueBoundary(bytes[cursor])) {
		const byte = bytes[cursor];
		switch (state) {
			case "start":
				if (byte === 0x2d) state = "minus";
				else if (byte === 0x30) state = "zero";
				else if (byte !== undefined && byte >= 0x31 && byte <= 0x39) state = "integer";
				else return invalidCallbackResult("invalid number value");
				break;
			case "minus":
				if (byte === 0x30) state = "zero";
				else if (byte !== undefined && byte >= 0x31 && byte <= 0x39) state = "integer";
				else return invalidCallbackResult("invalid number value");
				break;
			case "zero":
			case "integer":
				if (byte !== undefined && byte >= 0x30 && byte <= 0x39) {
					if (state === "zero") return invalidCallbackResult("invalid number value");
				} else if (byte === 0x2e) state = "dot";
				else if (byte === 0x65 || byte === 0x45) state = "exponent";
				else return invalidCallbackResult("invalid number value");
				break;
			case "dot":
				if (byte !== undefined && byte >= 0x30 && byte <= 0x39) state = "fraction";
				else return invalidCallbackResult("invalid number value");
				break;
			case "fraction":
				if (byte !== undefined && byte >= 0x30 && byte <= 0x39) break;
				if (byte === 0x65 || byte === 0x45) state = "exponent";
				else return invalidCallbackResult("invalid number value");
				break;
			case "exponent":
				if (byte === 0x2b || byte === 0x2d) state = "exponentSign";
				else if (byte !== undefined && byte >= 0x30 && byte <= 0x39) {
					state = "exponentDigits";
				} else return invalidCallbackResult("invalid number value");
				break;
			case "exponentSign":
				if (byte !== undefined && byte >= 0x30 && byte <= 0x39) {
					state = "exponentDigits";
				} else return invalidCallbackResult("invalid number value");
				break;
			case "exponentDigits":
				if (byte === undefined || byte < 0x30 || byte > 0x39) {
					return invalidCallbackResult("invalid number value");
				}
				break;
		}
		cursor += 1;
	}
	if (
		state !== "zero" &&
		state !== "integer" &&
		state !== "fraction" &&
		state !== "exponentDigits"
	) {
		return invalidCallbackResult("incomplete number value");
	}
	return cursor;
}

type JsonFrame = {
	state:
		| "arrayValueOrEnd"
		| "arrayValueRequired"
		| "arrayCommaOrEnd"
		| "objectNameOrEnd"
		| "objectNameRequired"
		| "objectColon"
		| "objectValue"
		| "objectCommaOrEnd";
};

function scanJsonValue(bytes: Buffer, start: number): number {
	const stack: JsonFrame[] = [];
	let cursor = start;
	const startValue = (): void => {
		const first = bytes[cursor];
		switch (first) {
			case 0x22:
				cursor = scanJsonString(bytes, cursor).end;
				return;
			case 0x5b:
				cursor += 1;
				stack.push({ state: "arrayValueOrEnd" });
				return;
			case 0x7b:
				cursor += 1;
				stack.push({ state: "objectNameOrEnd" });
				return;
			case 0x74:
				cursor = scanJsonLiteral(bytes, cursor, "true");
				return;
			case 0x66:
				cursor = scanJsonLiteral(bytes, cursor, "false");
				return;
			case 0x6e:
				cursor = scanJsonLiteral(bytes, cursor, "null");
				return;
			default:
				if (first === 0x2d || (first !== undefined && first >= 0x30 && first <= 0x39)) {
					cursor = scanJsonNumber(bytes, cursor);
					return;
				}
				return invalidCallbackResult("expected JSON value");
		}
	};

	startValue();
	while (stack.length > 0) {
		const frame = stack[stack.length - 1];
		if (frame === undefined) return invalidCallbackResult("missing parser frame");
		cursor = skipJsonWhitespace(bytes, cursor);
		switch (frame.state) {
			case "arrayValueOrEnd":
				if (bytes[cursor] === 0x5d) {
					cursor += 1;
					stack.pop();
				} else {
					frame.state = "arrayCommaOrEnd";
					startValue();
				}
				break;
			case "arrayValueRequired":
				if (bytes[cursor] === 0x5d) return invalidCallbackResult("trailing array comma");
				frame.state = "arrayCommaOrEnd";
				startValue();
				break;
			case "arrayCommaOrEnd":
				if (bytes[cursor] === 0x2c) {
					cursor += 1;
					frame.state = "arrayValueRequired";
				} else if (bytes[cursor] === 0x5d) {
					cursor += 1;
					stack.pop();
				} else return invalidCallbackResult("expected array comma or end");
				break;
			case "objectNameOrEnd":
				if (bytes[cursor] === 0x7d) {
					cursor += 1;
					stack.pop();
				} else {
					cursor = scanJsonString(bytes, cursor).end;
					frame.state = "objectColon";
				}
				break;
			case "objectNameRequired":
				if (bytes[cursor] === 0x7d) return invalidCallbackResult("trailing object comma");
				cursor = scanJsonString(bytes, cursor).end;
				frame.state = "objectColon";
				break;
			case "objectColon":
				if (bytes[cursor] !== 0x3a) return invalidCallbackResult("expected object colon");
				cursor += 1;
				frame.state = "objectValue";
				break;
			case "objectValue":
				frame.state = "objectCommaOrEnd";
				startValue();
				break;
			case "objectCommaOrEnd":
				if (bytes[cursor] === 0x2c) {
					cursor += 1;
					frame.state = "objectNameRequired";
				} else if (bytes[cursor] === 0x7d) {
					cursor += 1;
					stack.pop();
				} else return invalidCallbackResult("expected object comma or end");
				break;
		}
	}
	return cursor;
}

function decodeCallbackResult(frame: Uint8Array): Uint8Array | undefined {
	const bytes = Buffer.from(frame.buffer, frame.byteOffset, frame.byteLength);
	requireValidUtf8(bytes);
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
	let topLevelClosed = false;
	while (!topLevelClosed) {
		if (cursor >= bytes.length) {
			return invalidCallbackResult("unterminated top-level object");
		}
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
		topLevelClosed = true;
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
		'{"value":1,"va\\u006cue":2}',
	]) {
		assert.throws(
			() => decodeCallbackResult(Buffer.from(frame)),
			/callback result/,
			frame,
		);
	}
});

const malformedCallbackValues: ReadonlyArray<readonly [string, Buffer]> = [
	["top-level comma at EOF", Buffer.from('{"value":1,')],
	["top-level comma and whitespace at EOF", Buffer.from('{"value":1,   ')],
	[
		"escaped top-level value name and comma at EOF",
		Buffer.from('{"va\\u006cue":1,'),
	],
	[
		"top-level composite member and comma at EOF",
		Buffer.from('{"value":{"n":1},'),
	],
	["top-level missing close without comma", Buffer.from('{"value":1')],
	["array trailing comma", Buffer.from('{"value":[1,]}')],
	["array leading comma", Buffer.from('{"value":[,1]}')],
	["object missing colon", Buffer.from('{"value":{"a" 1}}')],
	["object missing value", Buffer.from('{"value":{"a":}}')],
	["object missing member comma", Buffer.from('{"value":{"a":1 "b":2}}')],
	["object trailing comma", Buffer.from('{"value":{"a":1,}}')],
	["mismatched nesting", Buffer.from('{"value":[{"a":1]]}')],
	["malformed nested number", Buffer.from('{"value":[1e]}')],
	["malformed nested literal", Buffer.from('{"value":{"a":tru}}')],
	["trailing composite junk", Buffer.from('{"value":[1]false}')],
	[
		"invalid UTF-8 continuation",
		Buffer.concat([
			Buffer.from('{"value":"'),
			Buffer.from([0xc2, 0x20]),
			Buffer.from('"}'),
		]),
	],
	[
		"overlong UTF-8",
		Buffer.concat([
			Buffer.from('{"value":"'),
			Buffer.from([0xc0, 0xaf]),
			Buffer.from('"}'),
		]),
	],
	[
		"UTF-8 surrogate",
		Buffer.concat([
			Buffer.from('{"value":"'),
			Buffer.from([0xed, 0xa0, 0x80]),
			Buffer.from('"}'),
		]),
	],
	[
		"UTF-8 above U+10FFFF",
		Buffer.concat([
			Buffer.from('{"value":"'),
			Buffer.from([0xf4, 0x90, 0x80, 0x80]),
			Buffer.from('"}'),
		]),
	],
	[
		"unescaped string control byte",
		Buffer.concat([
			Buffer.from('{"value":"a'),
			Buffer.from([0x01]),
			Buffer.from('b"}'),
		]),
	],
	["unknown string escape", Buffer.from('{"value":"\\x"}')],
	["unpaired high surrogate escape", Buffer.from('{"value":"\\uD800"}')],
	["unpaired low surrogate escape", Buffer.from('{"value":"\\uDC00"}')],
	[
		"invalid surrogate pair escape",
		Buffer.from('{"value":"\\uD800\\u0041"}'),
	],
];

for (const [description, frame] of malformedCallbackValues) {
	test(`callback result decoder rejects ${description}`, () => {
		assert.throws(() => decodeCallbackResult(frame), /callback result/);
	});
}

test("callback result decoder accepts a deeply nested value without recursion", () => {
	const depth = 65_536;
	const prefix = Buffer.from('{"value":');
	const value = Buffer.concat([
		Buffer.alloc(depth, "["),
		Buffer.from("0"),
		Buffer.alloc(depth, "]"),
	]);
	const frame = Buffer.concat([prefix, value, Buffer.from("}")]);
	assert.deepEqual(decodeCallbackResult(frame), value);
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
	const closedWithWhitespace = Buffer.from('{"value":1} \t\r\n');
	assert.equal(
		Buffer.from(decodeCallbackResult(closedWithWhitespace) ?? []).toString(),
		"1",
	);
	const nestedDuplicates = Buffer.from('{"value":{"n":1e+02,"n":2}}');
	assert.equal(
		Buffer.from(decodeCallbackResult(nestedDuplicates) ?? []).toString(),
		'{"n":1e+02,"n":2}',
	);
	const surrogatePair = Buffer.from('{"value":"\\uD83D\\uDE00"}');
	assert.equal(
		Buffer.from(decodeCallbackResult(surrogatePair) ?? []).toString(),
		'"\\uD83D\\uDE00"',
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
