import { z } from "zod/v3";

export const legacySchema = z.object({
  address: z.string().ip(),
  network: z.string().cidr(),
  optionCoerce: z.string({ coerce: true }).trim().min(1),
  legacy: z.coerce.string().trim(),
});

export function parseLegacy(input: unknown) {
  return legacySchema.safeParse(input);
}
