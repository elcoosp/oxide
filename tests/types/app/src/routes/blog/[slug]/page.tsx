export default function Post({ params }: { params: { slug: string } }) {
  return <main>post {params.slug}</main>
}
