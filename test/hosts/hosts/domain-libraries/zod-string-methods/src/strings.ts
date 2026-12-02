import { z } from "zod";

export const stringSchema = z.object({
  chained: z.string().trim().min(1),
  length: z.string().min(1),
  trimmed: z.string().trim(),
  formatted: z.string().email(),
  pattern: z.string().regex(/^ab/).includes("b").endsWith("c"),
  normalized: z.string().normalize("NFC").toUpperCase().length(1),
  optional: z.string().trim().optional(),
  nullable: z.string().trim().nullable(),
  optionalNullable: z.string().trim().optional().nullable(),
  defaulted: z.string().trim().nullable().default("fallback"),
  optionalDefault: z.string().trim().default("fallback").optional(),
});

export function parseStrings(input: unknown) {
  return stringSchema.safeParse(input);
}

const custom = {
  optional: () => ({ trim: () => z.string().default("custom") }),
};
function dynamicField() {
  return z.string().default("fallback");
}

export const mixedSchema = z.object({
  known: z.string().trim(),
  custom: custom.optional().trim(),
  transformed: z
    .string()
    .trim()
    .transform(() => null),
  overwritten: z
    .string()
    .trim()
    .overwrite((text) => text),
  dynamic: dynamicField(),
  coerced: z.coerce.string().trim(),
  narrowed: z
    .string()
    .trim()
    .nullable()
    .refine((value) => value !== null),
});

export function parseMixed(input: unknown) {
  return mixedSchema.safeParse(input);
}
