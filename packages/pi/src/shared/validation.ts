import { z } from "zod";

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseJson(raw: string, description = "JSON value"): unknown {
  try {
    const decoded: unknown = JSON.parse(raw);
    return decoded;
  } catch (error) {
    throw new Error(`${description} is not valid JSON`, { cause: error });
  }
}

export function parseWithSchema<T>(
  schema: z.ZodType<T>,
  value: unknown,
  description: string,
  verb = "is invalid",
): T {
  const result = schema.safeParse(value);
  if (result.success) return result.data;
  throw new Error(`${description} ${verb}: ${z.prettifyError(result.error)}`, {
    cause: result.error,
  });
}
