import { z } from "zod/v3";

export const legacySchema = z.object({
  address: z.string().ip(),
  network: z.string().cidr(),
  legacy: z.coerce.string().trim(),
});

export function parseLegacy(input: unknown) {
  return legacySchema.safeParse(input);
}
