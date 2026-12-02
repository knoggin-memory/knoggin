<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script lang="ts">
  import type { SharedAppRemoval } from '$lib/api/shapes';
  import type { StoreOwner } from '$lib/api/shapes';

  let { apps }: { apps: SharedAppRemoval[] } = $props();
  const takingOver = $derived(apps.filter((a) => a.successor !== null));
  const deleting = $derived(apps.filter((a) => a.successor === null));
  const ownerName = (owner: StoreOwner | null) => owner?.name ?? 'an unnamed member';
</script>

{#if takingOver.length}
  <div>
    <p class="dialog-text">Shared apps that will be handed over</p>
    <ul>{#each takingOver as app (app.id)}<li>{app.name} → {ownerName(app.successor)}</li>{/each}</ul>
  </div>
{/if}
{#if deleting.length}
  <div>
    <p class="dialog-text">Shared apps scheduled for deletion</p>
    <ul>{#each deleting as app (app.id)}<li>{app.name}</li>{/each}</ul>
  </div>
{/if}

<style>
  ul { margin: var(--space-1) 0 0; padding-inline-start: var(--space-5); overflow-wrap: anywhere; }
</style>
