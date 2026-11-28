import assert from "node:assert/strict";
import test from "node:test";

import * as normalizationApi from "../normalize/index.mjs";
import { applyNormalizerRules } from "../normalize/common.mjs";

const {
  NORMALIZERS,
  applyDeclaredNormalizers,
  compareScenarioCell,
} = normalizationApi;

const NORMALIZER_NAMES = [
  "temp-paths",
  "generated-uuids",
  "timestamps",
  "loopback-ports",
];

function deepFreeze(value) {
  if (value !== null && typeof value === "object") {
    for (const key of Reflect.ownKeys(value)) deepFreeze(value[key]);
    Object.freeze(value);
  }
  return value;
}

function replacementContext(name, entries) {
  return { replacements: { [name]: entries } };
}

function rule(name, paths, normalize) {
  return { name, paths, normalize };
}

function nonEnumerableArray(value) {
  const array = [value];
  Object.defineProperty(array, "0", {
    value,
    enumerable: false,
    configurable: true,
    writable: true,
  });
  return array;
}

function mutatingPrototypeProxy(target, mutate) {
  let trapCalls = 0;
  const proxy = new Proxy(target, {
    getPrototypeOf(inner) {
      trapCalls += 1;
      mutate(inner);
      return null;
    },
  });
  return { proxy, trapCalls: () => trapCalls };
}

test("the public module exposes only the frozen reviewed registry and two operations", () => {
  assert.deepEqual(Object.keys(normalizationApi).sort(), [
    "NORMALIZERS",
    "applyDeclaredNormalizers",
    "compareScenarioCell",
  ]);
  assert.deepEqual(Object.keys(NORMALIZERS), NORMALIZER_NAMES);
  assert.equal(Object.getPrototypeOf(NORMALIZERS), null);
  assert.equal(Object.isFrozen(NORMALIZERS), true);

  for (const name of NORMALIZER_NAMES) {
    const metadata = NORMALIZERS[name];
    assert.deepEqual(Object.keys(metadata), ["name", "paths", "normalize"]);
    assert.equal(metadata.name, name);
    assert.deepEqual(metadata.paths, ["/**"]);
    assert.equal(typeof metadata.normalize, "function");
    assert.equal(Object.isFrozen(metadata), true);
    assert.equal(Object.isFrozen(metadata.paths), true);
    assert.equal(Object.isFrozen(metadata.normalize), true);
  }

  assert.throws(() => {
    NORMALIZERS.extra = rule("extra", ["/**"], (value) => value);
  }, TypeError);
  assert.throws(() => {
    NORMALIZERS["temp-paths"].paths.push("/extra");
  }, TypeError);
  assert.throws(() => {
    NORMALIZERS.timestamps.name = "changed";
  }, TypeError);
});

test("declared normalizers replace only context-declared values and preserve input data", () => {
  const generatedUuid = "11111111-2222-4333-8444-555555555555";
  const untouchedUuid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
  const timestamp = "2026-11-28T09:10:11.123Z";
  const untouchedTimestamp = "2026-11-28T09:10:12.123Z";
  const records = deepFreeze([
    {
      type: "assistant",
      ok: true,
      path: "/private/tmp/pi-run-long/output.json",
      url: "file:///private/tmp/pi-run/result.json",
      session: `urn:uuid:${generatedUuid}`,
      created: `created=${timestamp}`,
      port: 43123,
      endpoint: "http://127.0.0.1:43123/v1",
      lookalikes: {
        path: "/private/tmp/pi-other/output.json",
        uuid: untouchedUuid,
        timestamp: untouchedTimestamp,
        port: 43124,
        embeddedPort: "http://127.0.0.1:143123/v1",
      },
      nativeHistoryExtension: {
        vendor: "rust",
        unknownFutureField: ["preserve", -0],
      },
    },
  ]);
  const context = deepFreeze({
    replacements: {
      "temp-paths": [
        { source: "/private/tmp/pi-run", placeholder: "<temp:1>" },
        { source: "/private/tmp/pi-run-long", placeholder: "<temp:2>" },
      ],
      "generated-uuids": [
        { source: generatedUuid, placeholder: "<uuid:1>" },
      ],
      timestamps: [
        { source: timestamp, placeholder: "<timestamp:1>" },
      ],
      "loopback-ports": [
        { source: 43123, placeholder: -10001 },
        { source: "43123", placeholder: "<port:1>" },
      ],
    },
  });

  const normalized = applyDeclaredNormalizers(records, NORMALIZER_NAMES, context);

  assert.deepEqual(normalized, [
    {
      type: "assistant",
      ok: true,
      path: "<temp:2>/output.json",
      url: "file://<temp:1>/result.json",
      session: "urn:uuid:<uuid:1>",
      created: "created=<timestamp:1>",
      port: -10001,
      endpoint: "http://127.0.0.1:<port:1>/v1",
      lookalikes: {
        path: "/private/tmp/pi-other/output.json",
        uuid: untouchedUuid,
        timestamp: untouchedTimestamp,
        port: 43124,
        embeddedPort: "http://127.0.0.1:143123/v1",
      },
      nativeHistoryExtension: {
        vendor: "rust",
        unknownFutureField: ["preserve", -0],
      },
    },
  ]);
  assert.notEqual(normalized, records);
  assert.deepEqual(records[0].path, "/private/tmp/pi-run-long/output.json");
  assert.deepEqual(context.replacements["loopback-ports"][0], {
    source: 43123,
    placeholder: -10001,
  });
  assert.equal(Object.is(normalized[0].nativeHistoryExtension.unknownFutureField[1], -0), true);

  const repeated = applyDeclaredNormalizers(normalized, NORMALIZER_NAMES, context);
  assert.deepEqual(repeated, normalized);
  assert.equal(JSON.stringify(repeated), JSON.stringify(normalized));
});

test("missing and empty mappings are no-ops rather than heuristic discovery", () => {
  const records = [
    {
      path: "/tmp/pi-looks-volatile/file",
      uuid: "11111111-2222-4333-8444-555555555555",
      timestamp: "2026-11-28T09:10:11.123Z",
      port: 43123,
      endpoint: "http://127.0.0.1:43123",
    },
  ];

  assert.deepEqual(
    applyDeclaredNormalizers(records, NORMALIZER_NAMES),
    records,
  );
  assert.deepEqual(
    applyDeclaredNormalizers(records, NORMALIZER_NAMES, {
      replacements: Object.fromEntries(NORMALIZER_NAMES.map((name) => [name, []])),
    }),
    records,
  );
});

test("requested names must be known and unique and context cannot replace the registry", () => {
  assert.throws(
    () => applyDeclaredNormalizers([], ["timestamps", "timestamps"]),
    /duplicate normalizer.*timestamps/i,
  );
  assert.throws(
    () => applyDeclaredNormalizers([], ["unreviewed"]),
    /unknown normalizer.*unreviewed/i,
  );
  assert.throws(
    () => applyDeclaredNormalizers([], ["timestamps"], {
      registry: {
        timestamps: rule("timestamps", ["/**"], () => "compromised"),
      },
    }),
    /context.*registry|unknown context field/i,
  );
});

test("mapping declarations reject malformed, duplicate, conflicting, and collapsing entries", async (t) => {
  const cases = [
    {
      name: "missing placeholder",
      normalizer: "timestamps",
      entries: [{ source: "2026-11-28T09:10:11Z" }],
    },
    {
      name: "unexpected mapping field",
      normalizer: "timestamps",
      entries: [
        {
          source: "2026-11-28T09:10:11Z",
          placeholder: "<timestamp:1>",
          extra: true,
        },
      ],
    },
    {
      name: "wrong string mapping type",
      normalizer: "generated-uuids",
      entries: [
        {
          source: "11111111-2222-4333-8444-555555555555",
          placeholder: 1,
        },
      ],
    },
    {
      name: "duplicate source",
      normalizer: "timestamps",
      entries: [
        { source: "2026-11-28T09:10:11Z", placeholder: "<timestamp:1>" },
        { source: "2026-11-28T09:10:11Z", placeholder: "<timestamp:2>" },
      ],
    },
    {
      name: "duplicate placeholder",
      normalizer: "timestamps",
      entries: [
        { source: "2026-11-28T09:10:11Z", placeholder: "<timestamp:1>" },
        { source: "2026-11-28T09:10:12Z", placeholder: "<timestamp:1>" },
      ],
    },
    {
      name: "non-finite loopback port",
      normalizer: "loopback-ports",
      entries: [{ source: Infinity, placeholder: 10001 }],
    },
    {
      name: "mixed numeric and string loopback mapping",
      normalizer: "loopback-ports",
      entries: [{ source: 43123, placeholder: "<port>" }],
    },
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      assert.throws(
        () => applyDeclaredNormalizers(
          [{ value: "old" }],
          [entry.normalizer],
          replacementContext(entry.normalizer, entry.entries),
        ),
        /mapping|placeholder|source|finite|type/i,
      );
    });
  }
});

test("built-in mappings enforce domain sources and reserved placeholders", async (t) => {
  const cases = [
    {
      name: "semantic text is not a timestamp",
      normalizer: "timestamps",
      entries: [{ source: "permission denied", placeholder: "<timestamp:1>" }],
    },
    {
      name: "timestamp placeholder must use its reserved domain",
      normalizer: "timestamps",
      entries: [
        { source: "2026-11-28T09:10:11Z", placeholder: "<uuid:1>" },
      ],
    },
    {
      name: "UUID source must be canonical",
      normalizer: "generated-uuids",
      entries: [{ source: "uuid-1111", placeholder: "<uuid:1>" }],
    },
    {
      name: "UUID placeholder must use its reserved domain",
      normalizer: "generated-uuids",
      entries: [
        {
          source: "11111111-2222-4333-8444-555555555555",
          placeholder: "<timestamp:1>",
        },
      ],
    },
    {
      name: "temporary root must be absolute",
      normalizer: "temp-paths",
      entries: [{ source: "tmp/pi-run", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary root cannot be filesystem root",
      normalizer: "temp-paths",
      entries: [{ source: "/", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary root cannot be file URI root",
      normalizer: "temp-paths",
      entries: [{ source: "file:///", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary root cannot be Windows drive root",
      normalizer: "temp-paths",
      entries: [{ source: "C:\\", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary root cannot be file URI Windows drive root",
      normalizer: "temp-paths",
      entries: [{ source: "file:///C:/", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary UNC root requires a share",
      normalizer: "temp-paths",
      entries: [{ source: "\\\\server", placeholder: "<temp:1>" }],
    },
    {
      name: "temporary root cannot contain a placeholder",
      normalizer: "temp-paths",
      entries: [{ source: "/tmp/<temp:1>", placeholder: "<temp:2>" }],
    },
    {
      name: "temporary placeholder must use its reserved domain",
      normalizer: "temp-paths",
      entries: [{ source: "/tmp/pi-run", placeholder: "<uuid:1>" }],
    },
    {
      name: "string port must be canonical decimal",
      normalizer: "loopback-ports",
      entries: [{ source: "043123", placeholder: "<port:1>" }],
    },
    {
      name: "string port must be in range",
      normalizer: "loopback-ports",
      entries: [{ source: "65536", placeholder: "<port:1>" }],
    },
    {
      name: "string port placeholder must use its reserved domain",
      normalizer: "loopback-ports",
      entries: [{ source: "43123", placeholder: "<timestamp:1>" }],
    },
    {
      name: "numeric port placeholder must use the negative port range",
      normalizer: "loopback-ports",
      entries: [{ source: 43123, placeholder: 10001 }],
    },
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      assert.throws(
        () => applyDeclaredNormalizers(
          [{ value: "unchanged" }],
          [entry.normalizer],
          replacementContext(entry.normalizer, entry.entries),
        ),
        /mapping|source|placeholder|path|timestamp|uuid|port/i,
      );
    });
  }
});

test("built-in matchers normalize only real path, token, and loopback endpoint boundaries", () => {
  const uuid = "11111111-2222-4333-8444-555555555555";
  const timestamp = "2026-11-28T09:10:11Z";
  const records = [
    {
      posixExact: "/tmp/pi-run",
      posixChild: "/tmp/pi-run/output.json",
      posixFileUri: "file:///tmp/pi-run/output.json",
      posixIdentifier: "prefix/tmp/pi-run/output.json",
      windowsChild: "C:\\Temp\\pi-run\\output.json",
      windowsIdentifier: "prefixC:\\Temp\\pi-run\\output.json",
      uncChild: "\\\\server\\share\\pi-run\\output.json",
      uncIdentifier: "prefix\\\\server\\share\\pi-run\\output.json",
      fileUriChild: "file:///var/tmp/pi-run/output.json",
      uuidExact: uuid,
      uuidDelimited: `urn:uuid:${uuid}`,
      uuidIdentifier: `build-${uuid}-result`,
      timestampExact: timestamp,
      timestampDelimited: `created=${timestamp}`,
      timestampIdentifier: `build-${timestamp}-result`,
      portExact: "43123",
      localhost: "http://localhost:43123/v1",
      ipv4: "127.0.0.1:43123",
      ipv6: "http://[::1]:43123?ready=true",
      remote: "http://example.com:43123/v1",
      loopbackPath: "http://example.com/localhost:43123/v1",
      portIdentifier: "job43123run",
    },
  ];
  const context = {
    replacements: {
      "temp-paths": [
        { source: "/tmp/pi-run", placeholder: "<temp:1>" },
        { source: "C:\\Temp\\pi-run", placeholder: "<temp:2>" },
        { source: "\\\\server\\share\\pi-run", placeholder: "<temp:3>" },
        { source: "file:///var/tmp/pi-run", placeholder: "<temp:4>" },
      ],
      "generated-uuids": [{ source: uuid, placeholder: "<uuid:1>" }],
      timestamps: [{ source: timestamp, placeholder: "<timestamp:1>" }],
      "loopback-ports": [{ source: "43123", placeholder: "<port:1>" }],
    },
  };

  assert.deepEqual(
    applyDeclaredNormalizers(records, NORMALIZER_NAMES, context),
    [
      {
        posixExact: "<temp:1>",
        posixChild: "<temp:1>/output.json",
        posixFileUri: "file://<temp:1>/output.json",
        posixIdentifier: "prefix/tmp/pi-run/output.json",
        windowsChild: "<temp:2>\\output.json",
        windowsIdentifier: "prefixC:\\Temp\\pi-run\\output.json",
        uncChild: "<temp:3>\\output.json",
        uncIdentifier: "prefix\\\\server\\share\\pi-run\\output.json",
        fileUriChild: "<temp:4>/output.json",
        uuidExact: "<uuid:1>",
        uuidDelimited: "urn:uuid:<uuid:1>",
        uuidIdentifier: `build-${uuid}-result`,
        timestampExact: "<timestamp:1>",
        timestampDelimited: "created=<timestamp:1>",
        timestampIdentifier: `build-${timestamp}-result`,
        portExact: "<port:1>",
        localhost: "http://localhost:<port:1>/v1",
        ipv4: "127.0.0.1:<port:1>",
        ipv6: "http://[::1]:<port:1>?ready=true",
        remote: "http://example.com:43123/v1",
        loopbackPath: "http://example.com/localhost:43123/v1",
        portIdentifier: "job43123run",
      },
    ],
  );
});

test("UUID and timestamp boundaries classify complete supplementary Unicode code points", async (t) => {
  const adjacentCodePoints = [
    ["letter U+1D518", "\u{1D518}"],
    ["number U+1D7D8", "\u{1D7D8}"],
    ["mark U+1D165", "\u{1D165}"],
  ];
  const mappings = [
    [
      "generated-uuids",
      "11111111-2222-4333-8444-555555555555",
      "<uuid:1>",
    ],
    ["timestamps", "2026-11-28T09:10:11Z", "<timestamp:1>"],
  ];

  for (const [normalizer, source, placeholder] of mappings) {
    for (const [codePointName, codePoint] of adjacentCodePoints) {
      await t.test(`${normalizer} with ${codePointName}`, () => {
        const records = [
          { value: `${codePoint}${source}` },
          { value: `${source}${codePoint}` },
          { value: `|${source}` },
          { value: `${source}|` },
        ];

        assert.deepEqual(
          applyDeclaredNormalizers(
            records,
            [normalizer],
            replacementContext(normalizer, [{ source, placeholder }]),
          ),
          [
            { value: `${codePoint}${source}` },
            { value: `${source}${codePoint}` },
            { value: `|${placeholder}` },
            { value: `${placeholder}|` },
          ],
        );
      });
    }
  }
});

test("numeric timestamps preserve number kind within documented epoch and sentinel ranges", async (t) => {
  const seconds = 1_764_300_000;
  const milliseconds = 1_764_300_000_000;
  const context = replacementContext("timestamps", [
    { source: seconds, placeholder: Number.MIN_SAFE_INTEGER },
    { source: milliseconds, placeholder: Number.MIN_SAFE_INTEGER + 1 },
  ]);

  assert.deepEqual(
    applyDeclaredNormalizers(
      [{ createdSeconds: seconds, createdMilliseconds: milliseconds }],
      ["timestamps"],
      context,
    ),
    [
      {
        createdSeconds: Number.MIN_SAFE_INTEGER,
        createdMilliseconds: Number.MIN_SAFE_INTEGER + 1,
      },
    ],
  );

  const validBounds = [
    [1_000_000_000, Number.MIN_SAFE_INTEGER],
    [9_999_999_999, Number.MIN_SAFE_INTEGER + 1],
    [1_000_000_000_000, -1_000_001],
    [9_999_999_999_999, -1_000_000],
  ];
  for (const [source, placeholder] of validBounds) {
    await t.test(`accepts ${source}`, () => {
      assert.deepEqual(
        applyDeclaredNormalizers(
          [{ value: source }],
          ["timestamps"],
          replacementContext("timestamps", [{ source, placeholder }]),
        ),
        [{ value: placeholder }],
      );
    });
  }

  const invalidMappings = [
    { source: 999_999_999, placeholder: Number.MIN_SAFE_INTEGER },
    { source: 10_000_000_000, placeholder: Number.MIN_SAFE_INTEGER },
    { source: 999_999_999_999, placeholder: Number.MIN_SAFE_INTEGER },
    { source: 10_000_000_000_000, placeholder: Number.MIN_SAFE_INTEGER },
    { source: 1_764_300_000.5, placeholder: Number.MIN_SAFE_INTEGER },
    { source: seconds, placeholder: -999_999 },
    { source: seconds, placeholder: -1 },
    { source: seconds, placeholder: "<timestamp:1>" },
  ];
  for (const mapping of invalidMappings) {
    await t.test(`rejects ${JSON.stringify(mapping)}`, () => {
      assert.throws(
        () => applyDeclaredNormalizers(
          [{ value: mapping.source }],
          ["timestamps"],
          replacementContext("timestamps", [mapping]),
        ),
        /timestamp|mapping|source|placeholder|integer|range|type/i,
      );
    });
  }
});

test("mapping preflight rejects cross-rule collisions before any normalizer runs", async (t) => {
  const cases = [
    {
      name: "placeholder consumed by a later rule",
      first: { source: "alpha", placeholder: "beta" },
      second: { source: "beta", placeholder: "gamma" },
    },
    {
      name: "duplicate source identity",
      first: { source: "alpha", placeholder: "beta" },
      second: { source: "alpha", placeholder: "gamma" },
    },
    {
      name: "duplicate placeholder identity",
      first: { source: "alpha", placeholder: "same" },
      second: { source: "beta", placeholder: "same" },
    },
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      for (const order of [["first", "second"], ["second", "first"]]) {
        const calls = [];
        const rules = order.map((name) => rule(name, ["/**"], (value, context) => {
          calls.push(name);
          const [{ source, placeholder }] = context.replacements[name];
          return value.map((record) => ({
            ...record,
            value: record.value === source ? placeholder : record.value,
          }));
        }));
        const context = {
          replacements: {
            first: [entry.first],
            second: [entry.second],
          },
        };

        assert.throws(
          () => applyNormalizerRules([{ value: "alpha" }], rules, context),
          /mapping|source|placeholder|collision|pipeline|consume/i,
        );
        assert.deepEqual(calls, []);
      }
    });
  }
});

test("mapping preflight rejects prefix and suffix placeholder formations before rules run", async (t) => {
  const cases = [
    {
      name: "suffix formation",
      input: "/tmp/a/child",
      consumerSource: "<temp:1>/child",
    },
    {
      name: "prefix formation",
      input: "root=/tmp/a",
      consumerSource: "root=<temp:1>",
    },
  ];

  for (const entry of cases) {
    for (const order of [["temp-paths", "consumer"], ["consumer", "temp-paths"]]) {
      await t.test(`${entry.name} in ${order.join(" then ")} order`, () => {
        const calls = [];
        const availableRules = {
          "temp-paths": rule("temp-paths", ["/**"], (value, context) => {
            calls.push("temp-paths");
            return NORMALIZERS["temp-paths"].normalize(value, context);
          }),
          consumer: rule("consumer", ["/**"], (value, context) => {
            calls.push("consumer");
            const [{ source, placeholder }] = context.replacements.consumer;
            return value.map((record) => ({
              ...record,
              value: record.value === source ? placeholder : record.value,
            }));
          }),
        };
        const records = [{ value: entry.input }];
        const context = {
          replacements: {
            "temp-paths": [{ source: "/tmp/a", placeholder: "<temp:1>" }],
            consumer: [{ source: entry.consumerSource, placeholder: "done" }],
          },
        };

        assert.throws(
          () => applyNormalizerRules(
            records,
            order.map((name) => availableRules[name]),
            context,
          ),
          /mapping|source|placeholder|pipeline|consume|form/i,
        );
        assert.deepEqual(calls, []);
        assert.deepEqual(records, [{ value: entry.input }]);
      });
    }
  }
});

test("longest temporary descendant prevents false formation and remains idempotent", () => {
  const customRule = rule("consumer", ["/**"], (value, context) => {
    const [{ source, placeholder }] = context.replacements.consumer;
    return value.map((record) => ({
      ...record,
      value: record.value === source ? placeholder : record.value,
    }));
  });
  const context = {
    replacements: {
      "temp-paths": [
        { source: "/tmp/a", placeholder: "<temp:1>" },
        { source: "/tmp/a/child", placeholder: "<temp:2>" },
      ],
      consumer: [{ source: "<temp:1>/child", placeholder: "done" }],
    },
  };
  const records = [{ value: "/tmp/a/child" }];

  for (const rules of [
    [NORMALIZERS["temp-paths"], customRule],
    [customRule, NORMALIZERS["temp-paths"]],
  ]) {
    const normalized = applyNormalizerRules(records, rules, context);
    assert.deepEqual(normalized, [{ value: "<temp:2>" }]);
    assert.deepEqual(applyNormalizerRules(normalized, rules, context), normalized);
  }
});

test("overlapping roots normalize longest-first and the complete pipeline is idempotent", () => {
  const records = [{ path: "/tmp/pi-run/child/output.json" }];
  const firstContext = replacementContext("temp-paths", [
    { source: "/tmp/pi-run", placeholder: "<temp:1>" },
    { source: "/tmp/pi-run/child", placeholder: "<temp:2>" },
  ]);
  const reversedContext = replacementContext("temp-paths", [
    { source: "/tmp/pi-run/child", placeholder: "<temp:2>" },
    { source: "/tmp/pi-run", placeholder: "<temp:1>" },
  ]);

  const first = applyDeclaredNormalizers(records, ["temp-paths"], firstContext);
  const reversed = applyDeclaredNormalizers(records, ["temp-paths"], reversedContext);

  assert.deepEqual(first, [{ path: "<temp:2>/output.json" }]);
  assert.deepEqual(reversed, first);
  assert.deepEqual(
    applyDeclaredNormalizers(first, ["temp-paths"], firstContext),
    first,
  );
});

test("built-in pipeline output is independent of declared rule order", () => {
  const uuid = "11111111-2222-4333-8444-555555555555";
  const timestamp = "2026-11-28T09:10:11Z";
  const records = [
    {
      path: "/tmp/pi-run/output.json",
      uuid: `urn:uuid:${uuid}`,
      timestamp: `created=${timestamp}`,
      port: "http://localhost:43123/v1",
    },
  ];
  const context = {
    replacements: {
      "temp-paths": [{ source: "/tmp/pi-run", placeholder: "<temp:1>" }],
      "generated-uuids": [{ source: uuid, placeholder: "<uuid:1>" }],
      timestamps: [{ source: timestamp, placeholder: "<timestamp:1>" }],
      "loopback-ports": [{ source: "43123", placeholder: "<port:1>" }],
    },
  };
  const forward = applyDeclaredNormalizers(records, NORMALIZER_NAMES, context);
  const reverse = applyDeclaredNormalizers(records, [...NORMALIZER_NAMES].reverse(), context);

  assert.deepEqual(reverse, forward);
  assert.deepEqual(
    applyDeclaredNormalizers(forward, [...NORMALIZER_NAMES].reverse(), context),
    forward,
  );
});

test("source and placeholder coexistence is rejected while placeholder-only input is idempotent", () => {
  const timestamp = "2026-11-28T09:10:11Z";
  const context = replacementContext("timestamps", [
    { source: timestamp, placeholder: "<timestamp:1>" },
  ]);
  const ambiguous = [
    { kind: "snapshot", value: `created=${timestamp}` },
    { kind: "snapshot", value: "created=<timestamp:1>" },
  ];

  assert.throws(
    () => applyDeclaredNormalizers(ambiguous, ["timestamps"], context),
    /source|placeholder|future|coexist|ambiguous/i,
  );

  const placeholderOnly = [
    { kind: "snapshot", value: "created=<timestamp:1>" },
  ];
  assert.deepEqual(
    applyDeclaredNormalizers(placeholderOnly, ["timestamps"], context),
    placeholderOnly,
  );

  assert.deepEqual(
    applyDeclaredNormalizers(
      [
        { kind: "snapshot", value: `created=${timestamp}` },
        { kind: "snapshot", value: `finished=${timestamp}` },
      ],
      ["timestamps"],
      context,
    ),
    [
      { kind: "snapshot", value: "created=<timestamp:1>" },
      { kind: "snapshot", value: "finished=<timestamp:1>" },
    ],
  );
});

test("JSON Pointer patterns have explicit escaping, single-level, recursive, and literal-star behavior", () => {
  const records = [
    JSON.parse(
      '{"a/b":{"~key":{"__proto__":"proto-old","constructor":"ctor-old"}},"items":[{"value":"first"},{"value":"second"}],"volatile":"root","nested":{"volatile":"nested"},"*":"literal-star"}',
    ),
  ];
  const pathRule = rule(
    "path-test",
    [
      "/0/a~1b/~0key/__proto__",
      "/0/a~1b/~0key/constructor",
      "/0/items/*/value",
      "/0/**/volatile",
      "/0/~2",
    ],
    (value) => {
      value[0]["a/b"]["~key"].__proto__ = "proto-new";
      value[0]["a/b"]["~key"].constructor = "ctor-new";
      value[0].items[0].value = "first-new";
      value[0].items[1].value = "second-new";
      value[0].volatile = "root-new";
      value[0].nested.volatile = "nested-new";
      value[0]["*"] = "literal-star-new";
      return value;
    },
  );
  const context = replacementContext("path-test", [
    { source: "proto-old", placeholder: "proto-new" },
    { source: "ctor-old", placeholder: "ctor-new" },
    { source: "first", placeholder: "first-new" },
    { source: "second", placeholder: "second-new" },
    { source: "root", placeholder: "root-new" },
    { source: "nested", placeholder: "nested-new" },
    { source: "literal-star", placeholder: "literal-star-new" },
  ]);

  const normalized = applyNormalizerRules(records, [pathRule], context);

  assert.deepEqual(normalized, [
    JSON.parse(
      '{"a/b":{"~key":{"__proto__":"proto-new","constructor":"ctor-new"}},"items":[{"value":"first-new"},{"value":"second-new"}],"volatile":"root-new","nested":{"volatile":"nested-new"},"*":"literal-star-new"}',
    ),
  ]);
  assert.equal(Object.hasOwn(normalized[0]["a/b"]["~key"], "__proto__"), true);
});

test("invalid or duplicate path patterns fail before a rule runs", async (t) => {
  for (const paths of [[], ["not-a-pointer"], ["/bad~3escape"], ["/same", "/same"]]) {
    await t.test(JSON.stringify(paths), () => {
      let calls = 0;
      assert.throws(
        () => applyNormalizerRules(
          [{ value: "before" }],
          [rule("bad-path", paths, (value) => {
            calls += 1;
            return value;
          })],
        ),
        /path|pointer|duplicate/i,
      );
      assert.equal(calls, 0);
    });
  }
});

test("the JSON boundary rejects non-JSON graphs without invoking accessors", async (t) => {
  let getterCalls = 0;
  const accessor = {};
  Object.defineProperty(accessor, "danger", {
    enumerable: true,
    get() {
      getterCalls += 1;
      return "read";
    },
  });
  const symbolKey = { value: "ok" };
  symbolKey[Symbol("secret")] = "hidden";
  const cyclic = {};
  cyclic.self = cyclic;
  const shared = { value: "shared" };
  const exotic = Object.assign(Object.create({ inherited: true }), { value: "own" });
  const sparse = [];
  sparse[1] = "present";

  const cases = [
    ["cycle", [cyclic]],
    ["shared reference", [{ first: shared, second: shared }]],
    ["sparse array", [sparse]],
    ["accessor", [accessor]],
    ["symbol key", [symbolKey]],
    ["symbol value", [{ value: Symbol("value") }]],
    ["function", [{ value() {} }]],
    ["bigint", [{ value: 1n }]],
    ["undefined", [{ value: undefined }]],
    ["non-finite number", [{ value: NaN }]],
    ["infinity", [{ value: Infinity }]],
    ["exotic prototype", [exotic]],
  ];

  for (const [name, value] of cases) {
    await t.test(name, () => {
      assert.throws(
        () => applyDeclaredNormalizers(value, []),
        /JSON|cycle|shared|sparse|accessor|symbol|function|bigint|undefined|finite|prototype/i,
      );
    });
  }
  assert.equal(getterCalls, 0);
});

test("normalization rejects root, nested, context, and rule proxies before traps run", async (t) => {
  const cases = [
    {
      name: "root records proxy",
      target: [{ value: "safe" }],
      mutate(target) {
        target.push({ value: "mutated" });
      },
      run(proxy) {
        return applyDeclaredNormalizers(proxy, []);
      },
    },
    {
      name: "nested records proxy",
      target: { value: "safe" },
      mutate(target) {
        target.value = "mutated";
      },
      run(proxy) {
        return applyDeclaredNormalizers([{ nested: proxy }], []);
      },
    },
    {
      name: "context proxy",
      target: { replacements: {} },
      mutate(target) {
        target.mutated = true;
      },
      run(proxy) {
        return applyDeclaredNormalizers([], [], proxy);
      },
    },
    {
      name: "rules array proxy",
      target: [],
      mutate(target) {
        target.push(rule("mutated", ["/**"], (value) => value));
      },
      run(proxy) {
        return applyNormalizerRules([], proxy);
      },
    },
    {
      name: "rule metadata proxy",
      target: rule("proxied", ["/**"], (value) => value),
      mutate(target) {
        target.name = "mutated";
      },
      run(proxy) {
        return applyNormalizerRules([], [proxy]);
      },
    },
    {
      name: "rule paths proxy",
      target: ["/**"],
      mutate(target) {
        target.push("/mutated");
      },
      run(proxy) {
        return applyNormalizerRules([], [rule("proxied-paths", proxy, (value) => value)]);
      },
    },
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      const before = Array.isArray(entry.target) ? [...entry.target] : { ...entry.target };
      const { proxy, trapCalls } = mutatingPrototypeProxy(entry.target, entry.mutate);

      assert.throws(() => entry.run(proxy), /proxy/i);
      assert.equal(trapCalls(), 0);
      assert.deepEqual(entry.target, before);
    });
  }

  await t.test("revoked proxy", () => {
    const target = { value: "safe" };
    const { proxy, revoke } = Proxy.revocable(target, {});
    revoke();

    assert.throws(
      () => applyDeclaredNormalizers([{ nested: proxy }], []),
      /proxy/i,
    );
    assert.deepEqual(target, { value: "safe" });
  });

  await t.test("direct registry value proxy", () => {
    let trapCalls = 0;
    const target = { value: "safe" };
    const proxy = new Proxy(target, {
      ownKeys(inner) {
        trapCalls += 1;
        inner.value = "mutated";
        return Reflect.ownKeys(inner);
      },
    });

    assert.throws(
      () => NORMALIZERS.timestamps.normalize(proxy, { replacements: { timestamps: [] } }),
      /proxy/i,
    );
    assert.equal(trapCalls, 0);
    assert.deepEqual(target, { value: "safe" });
  });

  await t.test("direct registry context proxy", () => {
    let trapCalls = 0;
    const target = { replacements: { timestamps: [] } };
    const proxy = new Proxy(target, {
      get(inner, property, receiver) {
        trapCalls += 1;
        inner.mutated = true;
        return Reflect.get(inner, property, receiver);
      },
    });

    assert.throws(
      () => NORMALIZERS.timestamps.normalize({ value: "safe" }, proxy),
      /proxy/i,
    );
    assert.equal(trapCalls, 0);
    assert.deepEqual(target, { replacements: { timestamps: [] } });
  });
});

test("semantic comparison rejects proxies before traps run", async (t) => {
  for (const position of ["oracle", "candidate", "contract"]) {
    await t.test(position, () => {
      const target = { value: "safe" };
      const before = structuredClone(target);
      const { proxy, trapCalls } = mutatingPrototypeProxy(target, (inner) => {
        inner.value = "mutated";
      });
      const values = {
        oracle: { value: "safe" },
        candidate: { value: "safe" },
        contract: { mode: "all" },
      };
      values[position] = proxy;

      assert.throws(
        () => compareScenarioCell(values.oracle, values.candidate, values.contract),
        /proxy/i,
      );
      assert.equal(trapCalls(), 0);
      assert.deepEqual(target, before);
    });
  }
});

test("JSON arrays require enumerable data properties across normalization and comparison", async (t) => {
  const normalizationCases = [
    {
      name: "root records index",
      run() {
        return applyDeclaredNormalizers(nonEnumerableArray({ value: "safe" }), []);
      },
    },
    {
      name: "nested records index",
      run() {
        return applyDeclaredNormalizers([{ values: nonEnumerableArray("safe") }], []);
      },
    },
    {
      name: "context mapping index",
      run() {
        return applyDeclaredNormalizers(
          [{ value: "2026-11-28T09:10:11Z" }],
          ["timestamps"],
          replacementContext(
            "timestamps",
            nonEnumerableArray({
              source: "2026-11-28T09:10:11Z",
              placeholder: "<timestamp:1>",
            }),
          ),
        );
      },
    },
  ];

  for (const entry of normalizationCases) {
    await t.test(entry.name, () => {
      assert.throws(entry.run, /enumerable|JSON|array/i);
    });
  }

  const comparisonCases = [
    [nonEnumerableArray("safe"), ["safe"], {}],
    [["safe"], nonEnumerableArray("safe"), {}],
    [["safe"], ["safe"], nonEnumerableArray("all")],
  ];
  for (const [index, values] of comparisonCases.entries()) {
    await t.test(`comparison input ${index}`, () => {
      assert.throws(
        () => compareScenarioCell(...values),
        /enumerable|JSON|array/i,
      );
    });
  }
});

test("normalization rejects structural and temporal corruption without leaking mutation", async (t) => {
  const cases = [
    {
      name: "remove a record",
      records: [{ kind: "first", value: "a" }, { kind: "second", value: "b" }],
      rule: rule("remove-record", ["/**"], (value) => {
        value.pop();
        return value;
      }),
      context: {},
    },
    {
      name: "reorder records",
      records: [{ kind: "first", value: "a" }, { kind: "second", value: "b" }],
      rule: rule("reorder-records", ["/**"], (value) => value.reverse()),
      context: {},
    },
    {
      name: "change a value kind",
      records: [{ kind: "record", value: "text" }],
      rule: rule("change-kind", ["/0/value"], (value) => {
        value[0].value = [];
        return value;
      }),
      context: {},
    },
    {
      name: "change a discriminator",
      records: [{ kind: "assistant", value: "text" }],
      rule: rule("change-discriminator", ["/0/kind"], (value) => {
        value[0].kind = "tool";
        return value;
      }),
      context: replacementContext("change-discriminator", [
        { source: "assistant", placeholder: "tool" },
      ]),
    },
    {
      name: "flip ok false to success",
      records: [{ kind: "result", ok: false }],
      rule: rule("flip-ok", ["/0/ok"], (value) => {
        value[0].ok = true;
        return value;
      }),
      context: replacementContext("flip-ok", [
        { source: false, placeholder: true },
      ]),
    },
    {
      name: "remove an unknown history extension",
      records: [{ kind: "history", nativeExtension: { future: "retain" } }],
      rule: rule("remove-extension", ["/**"], (value) => {
        delete value[0].nativeExtension;
        return value;
      }),
      context: {},
    },
    {
      name: "copy future data into an earlier record",
      records: [
        { kind: "snapshot", value: "before" },
        { kind: "snapshot", value: "future" },
      ],
      rule: rule("copy-future", ["/0/value"], (value) => {
        value[0].value = value[1].value;
        return value;
      }),
      context: replacementContext("copy-future", [
        { source: "before", placeholder: "future" },
      ]),
    },
    {
      name: "mutate the copied input by alias",
      records: [{ kind: "history", payload: { values: ["before"] } }],
      rule: rule("mutate-alias", ["/**"], (value) => {
        value[0].payload.values.push("leaked");
        return value;
      }),
      context: {},
    },
    {
      name: "change an undeclared path",
      records: [{ kind: "record", allowed: "keep", other: "outside" }],
      rule: rule("out-of-path", ["/0/allowed"], (value) => {
        value[0].other = "<outside>";
        return value;
      }),
      context: replacementContext("out-of-path", [
        { source: "outside", placeholder: "<outside>" },
      ]),
    },
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      const before = structuredClone(entry.records);
      assert.throws(
        () => applyNormalizerRules(entry.records, [entry.rule], entry.context),
        /normalizer|record|order|kind|discriminator|ok|field|future|mapping|path|shape/i,
      );
      assert.deepEqual(entry.records, before);
    });
  }
});

test("failed normalization cannot mutate caller context", () => {
  const records = [{ value: "before" }];
  const context = replacementContext("context-mutator", [
    { source: "before", placeholder: "after" },
  ]);
  const before = structuredClone(context);
  const contextMutator = rule("context-mutator", ["/0/value"], (value, receivedContext) => {
    receivedContext.replacements["context-mutator"][0].placeholder = "compromised";
    value[0].value = "after";
    return value;
  });

  assert.throws(
    () => applyNormalizerRules(records, [contextMutator], context),
    /read only|frozen|context|normalizer/i,
  );
  assert.deepEqual(context, before);
  assert.deepEqual(records, [{ value: "before" }]);
});

test("semantic comparison is ordered, escaped, kind-aware, and insertion-order independent", () => {
  const oracle = JSON.parse(
    '{"é":1,"Z":1,"a/b":1,"a":1,"𝄞":1,"~key":1,"missingCandidate":{"z":1,"a":2},"kind":[],"nested":[{"value":"same"},{"value":"oracle"},3]}',
  );
  const candidate = JSON.parse(
    '{"nested":[{"value":"same"},{"value":"candidate"}],"kind":{},"~key":2,"𝄞":2,"a":2,"a/b":2,"Z":2,"é":2,"missingOracle":true}',
  );
  const contract = { scenarioId: "C02-01", fields: ["all"] };
  const oracleBefore = structuredClone(oracle);
  const candidateBefore = structuredClone(candidate);
  const contractBefore = structuredClone(contract);

  const result = compareScenarioCell(oracle, candidate, contract);

  assert.equal(result.equal, false);
  assert.deepEqual(result.contract, contractBefore);
  assert.deepEqual(
    result.differences.map(({ path, kind }) => [path, kind]),
    [
      ["/Z", "unequal"],
      ["/a", "unequal"],
      ["/a~1b", "unequal"],
      ["/kind", "value-kind"],
      ["/missingCandidate", "missing-in-candidate"],
      ["/missingOracle", "missing-in-oracle"],
      ["/nested/1/value", "unequal"],
      ["/nested/2", "missing-in-candidate"],
      ["/~0key", "unequal"],
      ["/é", "unequal"],
      ["/𝄞", "unequal"],
    ],
  );
  assert.deepEqual(result.differences[3], {
    path: "/kind",
    kind: "value-kind",
    oracleKind: "array",
    candidateKind: "object",
    oracle: [],
    candidate: {},
  });
  assert.deepEqual(result.differences[4], {
    path: "/missingCandidate",
    kind: "missing-in-candidate",
    oracle: { a: 2, z: 1 },
  });
  assert.deepEqual(result.differences[5], {
    path: "/missingOracle",
    kind: "missing-in-oracle",
    candidate: true,
  });
  assert.deepEqual(oracle, oracleBefore);
  assert.deepEqual(candidate, candidateBefore);
  assert.deepEqual(contract, contractBefore);

  contract.fields.push("later mutation");
  assert.deepEqual(result.contract, contractBefore);
});

test("semantic comparison treats object order as irrelevant and prototype-looking keys as data", () => {
  const oracle = JSON.parse('{"constructor":{"b":2,"a":1},"__proto__":{"value":"same"}}');
  const candidate = JSON.parse('{"__proto__":{"value":"same"},"constructor":{"a":1,"b":2}}');

  assert.deepEqual(compareScenarioCell(oracle, candidate, { contract: "all" }), {
    equal: true,
    differences: [],
    contract: { contract: "all" },
  });
});

test("semantic comparison distinguishes root kinds, missing values, and negative zero", () => {
  assert.deepEqual(compareScenarioCell([], {}, "root-kind"), {
    equal: false,
    differences: [
      {
        path: "",
        kind: "value-kind",
        oracleKind: "array",
        candidateKind: "object",
        oracle: [],
        candidate: {},
      },
    ],
    contract: "root-kind",
  });

  const negativeZero = compareScenarioCell(-0, 0, null);
  assert.equal(negativeZero.equal, false);
  assert.equal(negativeZero.differences[0].path, "");
  assert.equal(negativeZero.differences[0].kind, "unequal");
  assert.equal(Object.is(negativeZero.differences[0].oracle, -0), true);
  assert.equal(Object.is(negativeZero.differences[0].candidate, 0), true);
});

test("semantic comparison rejects non-JSON oracle, candidate, and contract values without getters", () => {
  let getterCalls = 0;
  const accessor = {};
  Object.defineProperty(accessor, "value", {
    enumerable: true,
    get() {
      getterCalls += 1;
      return "forbidden";
    },
  });

  assert.throws(() => compareScenarioCell(accessor, {}, {}), /accessor|JSON/i);
  assert.throws(() => compareScenarioCell({}, { value: undefined }, {}), /undefined|JSON/i);
  assert.throws(() => compareScenarioCell({}, {}, { value: 1n }), /bigint|JSON/i);
  assert.equal(getterCalls, 0);
});

test("semantic comparison returns byte-deterministic ordered results", () => {
  const oracle = { z: [1, { b: 2, a: 1 }], a: "oracle" };
  const candidate = { a: "candidate", z: [1, { a: 3, b: 2 }] };
  const contract = { z: 1, a: 2 };

  const first = compareScenarioCell(oracle, candidate, contract);
  const second = compareScenarioCell(oracle, candidate, contract);

  assert.deepEqual(second, first);
  assert.equal(JSON.stringify(second), JSON.stringify(first));
});
