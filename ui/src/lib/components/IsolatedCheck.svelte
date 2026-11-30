<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Whether an app runs in a container of its own. Shown only on a server: a local install
     cannot isolate an app. -->
<script lang="ts">
  import { session } from '$lib/session.svelte';
  import { ISOLATED } from '$lib/sentences';

  let {
    checked = $bindable(false),
    id,
    disabled = false,
    onchange,
  }: { checked?: boolean; id: string; disabled?: boolean; onchange?: (checked: boolean) => void } = $props();
</script>

{#if session.server}
  <label class="check" for={id}>
    <input {id} type="checkbox" bind:checked {disabled} onchange={(e) => onchange?.(e.currentTarget.checked)} />
    <span class="t"><span>{ISOLATED.label}</span><span class="hint">{ISOLATED.help}</span></span>
  </label>
{/if}
