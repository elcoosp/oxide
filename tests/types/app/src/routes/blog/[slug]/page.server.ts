// The type fixture's typed-params route: `/blog/[slug]` with a declared
// `searchSchema`. The generated `href` overload carries BOTH dimensions:
// `params: { slug: string }` and
// `opts?: { search?: Partial<S.InferOutput<typeof s__>>; hash?: string }` —
// the specs prove wrong params, missing params and wrong search types are
// rejected exactly where annotated.
export const searchSchema = {
  '~standard': {
    version: 1,
    vendor: 'oxide-type-fixture',
    // Standard Schema's InferOutput reads this phantom property — a real
    // schema library publishes it so consumers can infer the output type.
    types: undefined as unknown as { input: Record<string, string>; output: { tag: string } },
    validate(value: unknown): import('@standard-schema/spec').StandardSchemaV1.Result<{ tag: string }> {
      const raw = (value as Record<string, unknown>)?.tag
      if (typeof raw === 'string' && raw.length > 0) {
        return { value: { tag: raw } }
      }
      return { issues: [{ message: 'tag must be a non-empty string' }] }
    },
  },
} satisfies import('@standard-schema/spec').StandardSchemaV1<
  Record<string, string>,
  { tag: string }
>

export const load = ({ params }: { params: { slug: string } }) => ({
  slug: params.slug,
})
