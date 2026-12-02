const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"]);
const SCRUBBED_KEY_PATTERNS = [
  /^(?:HTTP|HTTPS|ALL|FTP)_PROXY$/i,
  /^NPM_CONFIG_(?:PROXY|HTTPS_PROXY)$/i,
  /(?:API[_-]?KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|AUTH)$/i,
];

export class NetworkSandboxError extends Error {
  constructor(code, message) {
    super(message);
    this.name = "NetworkSandboxError";
    this.code = code;
  }
}

export function isLoopbackHost(hostname) {
  if (typeof hostname !== "string") return false;
  const normalized = hostname.trim().toLowerCase();
  return LOOPBACK_HOSTS.has(normalized) || normalized.startsWith("127.");
}

export function assertLoopbackUrl(rawUrl) {
  let parsed;
  try {
    parsed = new URL(rawUrl);
  } catch {
    throw new NetworkSandboxError("ERR_NETWORK_INVALID_URL", `Invalid URL: ${rawUrl}`);
  }
  if (!isLoopbackHost(parsed.hostname)) {
    throw new NetworkSandboxError(
      "ERR_NETWORK_EXTERNAL_DENIED",
      `External network destination "${parsed.hostname}" is denied during isolated conformance execution`,
    );
  }
  return parsed.href;
}

export function scrubNetworkEnvironment(baseEnv = {}) {
  const result = {};
  for (const [key, value] of Object.entries(baseEnv)) {
    if (value === undefined) continue;
    if (SCRUBBED_KEY_PATTERNS.some((pattern) => pattern.test(key))) continue;
    result[key] = String(value);
  }
  result.PI_OFFLINE = "1";
  result.PI_SKIP_VERSION_CHECK = "1";
  result.NO_PROXY = "127.0.0.1,localhost,::1";
  result.no_proxy = "127.0.0.1,localhost,::1";
  return Object.freeze(result);
}

export function createNetworkSandboxPolicy({
  mode = "routine",
  platform = process.platform === "darwin"
    ? "macos"
    : process.platform === "win32"
      ? "windows"
      : "linux",
  isolationAvailable = false,
} = {}) {
  if (mode !== "formal" && mode !== "routine" && mode !== "baseline") {
    throw new NetworkSandboxError("ERR_NETWORK_MODE", `Unsupported network sandbox mode "${mode}"`);
  }

  if (mode === "formal" && !isolationAvailable) {
    return Object.freeze({
      mode,
      platform,
      state: "Blocked",
      formalEligible: false,
      reason: `Required loopback-only platform network isolation is unavailable on ${platform}`,
      unblockAction:
        "Run on a formal runner with loopback-only egress isolation enabled (e.g. Linux network namespace, macOS seatbelt profile, or Windows loopback firewall policy).",
      wrapEnvironment: scrubNetworkEnvironment,
      assertAllowedUrl: assertLoopbackUrl,
    });
  }

  const formalEligible = mode === "formal" && isolationAvailable;
  return Object.freeze({
    mode,
    platform,
    state: formalEligible ? "Formal" : "Routine",
    formalEligible,
    reason: formalEligible
      ? `Loopback-only isolation established on ${platform}`
      : `Routine ${mode} mode uses scrubbed offline environment without formal OS-level egress isolation`,
    wrapEnvironment: scrubNetworkEnvironment,
    assertAllowedUrl: assertLoopbackUrl,
  });
}

export function assertFormalLabelAllowed(policy) {
  if (!policy || typeof policy !== "object") {
    throw new NetworkSandboxError("ERR_NETWORK_POLICY", "Missing network sandbox policy");
  }
  if (policy.state === "Blocked") {
    throw new NetworkSandboxError("ERR_NETWORK_BLOCKED", policy.reason);
  }
  if (!policy.formalEligible) {
    throw new NetworkSandboxError(
      "ERR_NETWORK_NOT_FORMAL",
      "Routine network policy cannot be labeled as a formal conformance run",
    );
  }
  return true;
}
