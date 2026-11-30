<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- The small label of an app that runs in a container of its own. -->
<script lang="ts">
  import type { Store } from '$lib/api/shapes';
  import { ISOLATED } from '$lib/sentences';

  let { app }: { app: Store } = $props();
</script>

{#if app.isolated}<span class="tag" title={ISOLATED.label}>{ISOLATED.tag}</span>{/if}
