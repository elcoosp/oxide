// The type fixture's root route: a page whose loader declares a
// `searchSchema`. The generated `routes.d.ts` delegates this route's
// search type to `S.InferOutput<typeof s__>` — the schema value below is a
// plain Standard Schema V1 value (no third-party library: the fixture must
// typecheck with the workspace's own types only). The declared contract:
// the only search dimension is `page`, a positive integer.
export const searchSchema = {
  '~standard': {
    version: 1,
    vendor: 'oxide-type-fixture',
    // Standard Schema's InferOutput reads this phantom property — a real
    // schema library publishes it so consumers can infer the output type.
    types: undefined as unknown as { input: Record<string, string>; output: { page: number } },
    validate(value: unknown): import('@standard-schema/spec').StandardSchemaV1.Result<{ page: number }> {
      const raw = (value as Record<string, unknown>)?.page
      const page = typeof raw === 'string' ? Number(raw) : raw
      if (typeof page === 'number' && Number.isInteger(page) && page > 0) {
        return { value: { page } }
      }
      return { issues: [{ message: 'page must be a positive integer' }] }
    },
  },
} satisfies import('@standard-schema/spec').StandardSchemaV1<
  Record<string, string>,
  { page: number }
>

export const load = () => ({ title: 'Type fixture home' })
