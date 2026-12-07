import { readFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, resolve } from "node:path";

import { z } from "zod";

import type {
  ExtensionDiagnostic,
  GenerationManifest,
  GenerationRequest,
  ProjectTrustOutcome,
  ProjectTrustRequest,
  ProviderPluginManifest,
  SessionPluginManifest,
} from "../protocol/extension.js";
import { McpServerRegistry } from "../protocol/mcp-servers.js";
import { isRecord, parseJson, parseWithSchema } from "../shared/validation.js";
import { ExtensionUI } from "../ui/extension-ui.js";
import { CompatibilityResolver } from "./compatibility-resolver.js";
import { createExtensionEventBus } from "./event-bus.js";
import { createExtensionApi, createTrustProbeApi } from "./extension-api-factory.js";
import { createExtensionContext } from "./extension-context.js";
import { ExtensionRuntime } from "./extension-runtime.js";
import {
  callableSchema,
  callDynamic,
  callbackErrorMessage,
  commandSourceInfo,
  extensionId,
  type Contribution,
  type GenerationState,
  type HostGenerationCallbacks,
} from "./generation-state.js";
import { GenerationHookRegistry } from "./hook-registry.js";
import { providerModelSchema } from "./provider-stream.js";
import { RegistrationPlanner, type UnplannedAgentPluginManifest } from "./registration.js";

const require = createRequire(import.meta.url);

const projectTrustResultSchema = z.looseObject({
  trusted: z.enum(["yes", "no", "undecided"]),
  remember: z.boolean().optional(),
});
const resourcesDiscoverResultSchema = z.looseObject({
  skillPaths: z.array(z.string()).optional(),
  promptPaths: z.array(z.string()).optional(),
  themePaths: z.array(z.string()).optional(),
});

interface ExtensionLoaderDeps {
  createJiti: typeof import("jiti").createJiti;
  compatibilityResolver: CompatibilityResolver;
}

let cachedLoaderDeps: Promise<ExtensionLoaderDeps> | undefined;

/**
 * Lazily loads `jiti`, `@earendil-works/pi-tui`, and the `compat/` virtual
 * module surface only when JavaScript extensions are actually being loaded.
 */
function loadExtensionLoaderDeps(): Promise<ExtensionLoaderDeps> {
  cachedLoaderDeps ??= Promise.all([
    import("jiti"),
    import("@earendil-works/pi-tui"),
    import("../compat/index.js"),
  ]).then(([{ createJiti }, piTui, compatibilityApi]) => ({
    createJiti,
    compatibilityResolver: new CompatibilityResolver(require, {
      pi: compatibilityApi,
      tui: piTui,
    }),
  }));
  return cachedLoaderDeps;
}

export async function evaluateProjectTrust(request: ProjectTrustRequest): Promise<ProjectTrustOutcome> {
  const errors: ProjectTrustOutcome["errors"] = [];
  if (request.extensionPaths.length === 0) {
    return { remember: false, errors };
  }

  const { createJiti, compatibilityResolver } = await loadExtensionLoaderDeps();
  const controller = new AbortController();
  const ui = new ExtensionUI({
    agentDir: request.agentDir,
    cwd: request.cwd,
    outputPad: 1,
    showImages: false,
  });
  const baseContext = createExtensionContext({
    payload: { cwd: request.cwd },
    mode: request.mode,
    projectTrusted: false,
    signal: controller.signal,
    command: false,
    assertActive: () => undefined,
  });
  const trustContext = {
    cwd: request.cwd,
    mode: request.mode === "tui" ? "interactive" : request.mode,
    hasUI: false,
    ui: baseContext.ui,
  };

  for (const path of request.extensionPaths) {
    const handlers: ((event: Record<string, unknown>, ctx: typeof trustContext) => unknown)[] = [];
    const api = createTrustProbeApi(path, handlers);

    try {
      const jiti = createJiti(import.meta.url, {
        alias: compatibilityResolver.aliases,
        virtualModules: compatibilityResolver.virtualModules,
        moduleCache: false,
        interopDefault: true,
      });
      const imported = await ui.run(() => jiti.import<unknown>(path, { default: true }));
      const factory = parseWithSchema(callableSchema, imported, `Extension default export (${path})`);
      await ui.run(() => callDynamic(factory, undefined, [api]));
    } catch (error) {
      errors.push({ path, message: callbackErrorMessage(error) });
      continue;
    }

    for (const handler of [...handlers]) {
      try {
        const rawResult = await ui.run(() => handler({ type: "project_trust", cwd: request.cwd }, trustContext));
        if (rawResult === undefined || rawResult === null) continue;
        const parsed = projectTrustResultSchema.safeParse(rawResult);
        if (!parsed.success) {
          errors.push({
            path,
            message: `pi.on("project_trust") returned an invalid result: ${z.prettifyError(parsed.error)}`,
          });
          continue;
        }
        if (parsed.data.trusted === "undecided") continue;
        return {
          decision: parsed.data.trusted,
          remember: parsed.data.remember ?? false,
          errors,
        };
      } catch (error) {
        errors.push({ path, message: callbackErrorMessage(error) });
      }
    }
  }

  return { remember: false, errors };
}

export async function prepareGeneration(
  generationId: string,
  request: GenerationRequest,
  host: HostGenerationCallbacks,
): Promise<GenerationManifest> {
  const extensions = request.extensionPaths.map((path, index) => ({ id: extensionId(index, path), path }));
  const runtime = new ExtensionRuntime(request.cwd, () => {
    host.requireGeneration(generationId);
  });
  const configuredThemePaths = Array.isArray(request.settings["themes"])
    ? request.settings["themes"].filter((entry): entry is string => typeof entry === "string")
    : [];
  const configuredThemeName = typeof request.settings["theme"] === "string" ? request.settings["theme"] : undefined;
  const state: GenerationState = {
    ui: new ExtensionUI({
      agentDir: request.agentDir,
      cwd: request.cwd,
      projectTrusted: request.projectTrusted,
      extraThemePaths: configuredThemePaths,
      themeName: configuredThemeName,
      outputPad: request.outputPad,
      showImages: request.showImages,
    }),
    callbacks: new Map(),
    active: new Map(),
    events: createExtensionEventBus(),
    mode: request.mode,
    projectTrusted: request.projectTrusted,
    workspace: request.workspace,
    settings: structuredClone(request.settings),
    runtime,
    flagValues: new Map(Object.entries(request.flagValues)),
    registeredFlags: new Map(),
    initializing: true,
    providerRegistrations: [],
    providerCallbacks: new Map(),
    resourcesDiscoverHooks: [],
    mcpServers: new McpServerRegistry(),
    streams: new Map(),
    nextCallbackId: 0,
    hooks: new GenerationHookRegistry(extensions.map((extension) => extension.id)),
    sources: new Map(extensions.map((extension) => [extension.id, extension.path])),
    registrations: new RegistrationPlanner(),
  };
  host.registerGeneration(generationId, state);

  try {
    const agentPlugins: UnplannedAgentPluginManifest[] = [];
    const providerPlugins: ProviderPluginManifest[] = [];
    const sessionPlugins: SessionPluginManifest[] = [];
    const diagnostics: ExtensionDiagnostic[] = [];

    if (extensions.length > 0) {
      const { createJiti, compatibilityResolver } = await loadExtensionLoaderDeps();
      for (const { id, path } of extensions) {
        const contribution: Contribution = {
          tools: [],
          commands: [],
          agentHooks: [],
          providerHooks: [],
          sessionHooks: [],
        };
        const api = createExtensionApi({
          host,
          generationId,
          pluginId: id,
          path,
          contribution,
          diagnostics,
          sourceInfo: commandSourceInfo(path, request),
          mcpServersChanged: request.mcpServersChanged,
        });
        const jiti = createJiti(import.meta.url, {
          alias: compatibilityResolver.aliases,
          virtualModules: compatibilityResolver.virtualModules,
          moduleCache: false,
          interopDefault: true,
        });
        try {
          const imported = await state.ui.run(() => jiti.import<unknown>(path, { default: true }));
          const factory = parseWithSchema(callableSchema, imported, `Extension default export (${path})`);
          await state.ui.run(() => callDynamic(factory, undefined, [api]));
        } catch (error) {
          const message = callbackErrorMessage(error);
          if (message.includes(path)) throw error;
          throw new Error(`Failed to load extension "${path}": ${message}`, { cause: error });
        }
        agentPlugins.push({
          id,
          tools: contribution.tools,
          commands: contribution.commands,
          hooks: contribution.agentHooks,
        });
        providerPlugins.push({ id, hooks: contribution.providerHooks });
        if (contribution.sessionHooks.length) {
          sessionPlugins.push({ id, hooks: contribution.sessionHooks });
        }
      }
    }

    const unknownFlags = [...state.flagValues.keys()].filter((name) => !state.registeredFlags.has(name));
    if (unknownFlags.length > 0) {
      throw new Error(
        `Unknown JavaScript extension flag${unknownFlags.length === 1 ? "" : "s"}: ${unknownFlags
          .map((name) => `--${name}`)
          .join(", ")}`,
      );
    }

    for (const mutation of request.mcpServerMutations) {
      const owner = extensions.find((extension) => extension.path === mutation.extensionPath);
      if (!owner) {
        throw new Error(`stale MCP server mutation for extension ${mutation.extensionPath}`);
      }
      if (mutation.type === "register") {
        state.mcpServers.register(owner.id, owner.path, mutation.name, mutation.config);
      } else {
        state.mcpServers.unregister(mutation.name, owner.path);
      }
    }

    state.initializing = false;

    const discoveredSkillPaths: string[] = [];
    const discoveredPromptPaths: string[] = [];
    const discoveredThemePaths: string[] = [];
    const appendUniquePaths = (target: string[], entries: readonly string[] | undefined, baseDir: string): void => {
      if (!entries?.length) return;
      for (const rawPath of entries) {
        const resolved = isAbsolute(rawPath) || rawPath.startsWith("~") ? rawPath : resolve(baseDir, rawPath);
        if (!target.includes(resolved)) target.push(resolved);
      }
    };
    for (const subscription of [...state.resourcesDiscoverHooks]) {
      const controller = new AbortController();
      const ctx = host.extensionContext({ cwd: request.cwd }, generationId, controller.signal, undefined, false);
      try {
        const rawResult = await state.ui.run(() =>
          subscription.handler({ type: "resources_discover", cwd: request.cwd, reason: request.reason }, ctx),
        );
        if (rawResult !== undefined && rawResult !== null) {
          const parsed = parseWithSchema(
            resourcesDiscoverResultSchema,
            rawResult,
            `pi.on("resources_discover") result (${subscription.path})`,
          );
          const extensionBaseDir = dirname(subscription.path);
          appendUniquePaths(discoveredSkillPaths, parsed.skillPaths, extensionBaseDir);
          appendUniquePaths(discoveredPromptPaths, parsed.promptPaths, extensionBaseDir);
          appendUniquePaths(discoveredThemePaths, parsed.themePaths, extensionBaseDir);
        }
      } catch (error) {
        diagnostics.push({
          pluginId: subscription.pluginId,
          path: subscription.path,
          feature: 'pi.on("resources_discover")',
          status: "error",
          message: callbackErrorMessage(error),
        });
      } finally {
        controller.abort();
      }
    }
    if (discoveredThemePaths.length > 0) {
      state.ui.setExtraThemePaths(discoveredThemePaths);
    }

    let storedAuth: Record<string, unknown> = {};
    try {
      const rawAuth = await readFile(join(request.agentDir, "auth.json"), "utf8");
      const parsedAuth = parseJson(rawAuth, "auth.json");
      if (isRecord(parsedAuth)) storedAuth = parsedAuth;
    } catch {
      storedAuth = {};
    }

    for (const registration of state.providerRegistrations) {
      const bundle = state.providerCallbacks.get(registration.name);
      const rawCredential = storedAuth[registration.name];
      const storedCredential = isRecord(rawCredential) ? rawCredential : undefined;
      const oauthCredentials =
        storedCredential && storedCredential["type"] === "oauth"
          ? (() => {
              const { type: _ignored, ...rest } = storedCredential;
              return rest;
            })()
          : undefined;

      if (!request.offline && bundle?.refreshModels) {
        const controller = new AbortController();
        let publishedModels: unknown[] | undefined;
        try {
          const refreshResult = await state.ui.run(() =>
            callDynamic(bundle.refreshModels!, undefined, [
              {
                credential: storedCredential,
                stored: undefined,
                allowNetwork: true,
                force: false,
                signal: controller.signal,
                baseUrl: typeof registration.config.baseUrl === "string" ? registration.config.baseUrl : undefined,
                publish: async (publication: unknown) => {
                  if (isRecord(publication) && Array.isArray(publication.models)) {
                    publishedModels = publication.models;
                  }
                  return true;
                },
              },
            ]),
          );
          const refreshedModels = Array.isArray(refreshResult) ? refreshResult : publishedModels;
          if (Array.isArray(refreshedModels)) {
            registration.config.models = refreshedModels.map((entry) =>
              parseWithSchema(providerModelSchema, entry, `pi.registerProvider refreshModels model (${bundle.path})`),
            );
          }
        } catch (error) {
          diagnostics.push({
            pluginId: bundle.pluginId,
            path: bundle.path,
            feature: "pi.registerProvider.refreshModels",
            status: "error",
            message: callbackErrorMessage(error),
          });
        } finally {
          controller.abort();
        }
      }

      if (oauthCredentials && bundle?.modifyModels) {
        try {
          const currentModels = Array.isArray(registration.config.models) ? registration.config.models : [];
          const modified = await state.ui.run(() =>
            callDynamic(bundle.modifyModels!, undefined, [currentModels, oauthCredentials]),
          );
          if (Array.isArray(modified)) {
            registration.config.models = modified.map((entry) =>
              parseWithSchema(providerModelSchema, entry, `pi.registerProvider oauth.modifyModels (${bundle.path})`),
            );
          }
        } catch (error) {
          diagnostics.push({
            pluginId: bundle.pluginId,
            path: bundle.path,
            feature: "pi.registerProvider.oauth.modifyModels",
            status: "error",
            message: callbackErrorMessage(error),
          });
        }
      }
    }

    return {
      generationId,
      dynamicHooks: true,
      agentPlugins: state.registrations.plan(agentPlugins),
      providerPlugins,
      providerRegistrations: state.providerRegistrations,
      mcpServerRegistrations: state.mcpServers.list(),
      sessionPlugins,
      discoveredResources: {
        skillPaths: discoveredSkillPaths,
        promptPaths: discoveredPromptPaths,
        themePaths: discoveredThemePaths,
      },
      diagnostics,
    };
  } catch (error) {
    host.retireGeneration(generationId);
    throw error;
  }
}
