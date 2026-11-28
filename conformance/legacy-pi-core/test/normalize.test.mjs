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
        { source: "/private/tmp/pi-run", placeholder: "<temp:short>" },
        { source: "/private/tmp/pi-run-long", placeholder: "<temp:long>" },
      ],
      "generated-uuids": [
        { source: generatedUuid, placeholder: "<uuid:session>" },
      ],
      timestamps: [
        { source: timestamp, placeholder: "<timestamp:created>" },
      ],
      "loopback-ports": [
        { source: 43123, placeholder: 10001 },
        { source: "43123", placeholder: "<port:server>" },
      ],
    },
  });

  const normalized = applyDeclaredNormalizers(records, NORMALIZER_NAMES, context);

  assert.deepEqual(normalized, [
    {
      type: "assistant",
      ok: true,
      path: "<temp:long>/output.json",
      url: "file://<temp:short>/result.json",
      session: "urn:uuid:<uuid:session>",
      created: "created=<timestamp:created>",
      port: 10001,
      endpoint: "http://127.0.0.1:<port:server>/v1",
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
    placeholder: 10001,
  });
  assert.equal(Object.is(normalized[0].nativeHistoryExtension.unknownFutureField[1], -0), true);

  const repeated = applyDeclaredNormalizers(records, NORMALIZER_NAMES, context);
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
      entries: [{ source: "old", placeholder: "new", extra: true }],
    },
    {
      name: "wrong string mapping type",
      normalizer: "generated-uuids",
      entries: [{ source: "uuid", placeholder: 1 }],
    },
    {
      name: "duplicate source",
      normalizer: "timestamps",
      entries: [
        { source: "old", placeholder: "<one>" },
        { source: "old", placeholder: "<two>" },
      ],
    },
    {
      name: "duplicate placeholder",
      normalizer: "timestamps",
      entries: [
        { source: "old-one", placeholder: "<same>" },
        { source: "old-two", placeholder: "<same>" },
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
