<script>
  import HmrTarget from '../../components/hmr-target.svelte'

  let { data = { message: '' } } = $props()
</script>

<main>
  <h1>Home</h1>
  <p>{data.message}</p>
  <HmrTarget />
</main>
