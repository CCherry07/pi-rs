export default function providerExtension(pi: any): void {
  const baseUrl = process.env.PI_C07_PROVIDER_URL ?? "http://127.0.0.1:1/v1";
  pi.registerProvider("c07-ext-provider", {
    baseUrl,
    apiKey: "c07-ext-key",
    api: "openai-completions",
    models: [
      {
        id: "c07-ext-model",
        name: "C07 Extension Model",
        reasoning: false,
        input: ["text"],
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        contextWindow: 32_000,
        maxTokens: 1_024,
      },
    ],
  });
}
