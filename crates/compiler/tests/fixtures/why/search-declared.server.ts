export const searchSchema = {
  q: { validate(value) { return { value: String(value) } } },
};

export async function load({ searchParams }) {
  const q = await searchParams.get('q');
  return { q };
}
