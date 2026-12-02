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
  nullishDefault: z.string().trim().default("fallback").nullish(),
});

export function parseStrings(input: unknown) {
  return stringSchema.safeParse(input);
}

const custom = {
  trim: () => z.string().nullable().default("custom"),
  optional: () => ({ trim: () => z.string().default("custom") }),
};
function dynamicField() {
  return z.string().default("fallback");
}

interface LabelValidator extends z.coerce.ZodCoercedString {}
const label: LabelValidator = z.coerce.string();

export const mixedSchema = z.object({
  known: z.string().trim(),
  customOptional: custom.trim().optional(),
  nonoptionalTransform: z
    .string()
    .trim()
    .transform(() => null)
    .nonoptional(),
  nullishTransform: z
    .string()
    .trim()
    .default("fallback")
    .transform(() => null)
    .nullish(),
  parensCoerce: z.coerce.string().trim(),
  custom: custom.optional().trim(),
  transformed: z
    .string()
    .trim()
    .transform(() => null),
  wrapped: z
    .string()
    .trim()
    .transform(() => null)
    .optional(),
  fallback: z
    .string()
    .trim()
    .transform((): string | null => null)
    .default("fallback"),
  overwritten: z
    .string()
    .trim()
    .overwrite((text) => text),
  dynamic: dynamicField(),
  coerced: z.coerce.string().trim(),
  label: label.trim(),
  narrowed: z
    .string()
    .trim()
    .nullable()
    .refine((value) => value !== null),
});

export function parseMixed(input: unknown) {
  return mixedSchema.safeParse(input);
}
