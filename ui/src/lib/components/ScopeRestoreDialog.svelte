<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script lang="ts">
  import Dialog from '$lib/components/Dialog.svelte';
  import { ApiError, get, post } from '$lib/api/client';
  import type { ScopeRestore } from '$lib/api/types/ScopeRestore';
  import type { ScopeRestoreRequest } from '$lib/api/types/ScopeRestoreRequest';
  import type { SnapshotSet } from '$lib/api/types/SnapshotSet';
  import { localMinute, scopePickTime, scopeReason, setName } from '$lib/snapshot-scopes';

  let {
    open = $bindable(false),
    base,
    sets,
    server,
    host,
    retention,
    onrun,
  }: {
    open?: boolean;
    base: string;
    sets: SnapshotSet[];
    server: boolean;
    host: string;
    retention: number;
    onrun: (job: ScopeRestore) => void;
  } = $props();

  let step = $state(1);
  let chosen = $state('');
  let date = $state('');
  let typed = $state('');
  let preview = $state<ScopeRestore | null>(null);
  let busy = $state(false);
  let error = $state('');
  let includeForgotten = $state(false);
  let max = $state('');
  let min = $state('');
  let operation = 0;
  const confirmation = $derived(server ? host : 'restore');
  const restorable = $derived(preview?.totals.ready ?? 0);
  const forgotten = $derived(preview?.totals.skippedByReason.would_undo_forget ?? 0);
  const dateValid = $derived(!!date && date >= min && date <= max && Number.isFinite(Date.parse(date)));
  const validTarget = $derived(!!chosen || dateValid);
  const selected = (): ScopeRestoreRequest => ({
    ...(chosen ? { set: chosen } : { at: new Date(date).toISOString() }),
    ...(includeForgotten ? { undoForgets: true } : {}),
  });

  $effect(() => {
    if (open) {
      const now = Date.now();
      max = localMinute(now);
      min = localMinute(now - retention * 86_400_000);
      return;
    }
    operation++;
    step = 1;
    chosen = '';
    date = '';
    typed = '';
    preview = null;
    busy = false;
    error = '';
    includeForgotten = false;
  });

  async function previewRestore(undoForgets = includeForgotten) {
    const current = ++operation;
    includeForgotten = undoForgets;
    step = 2;
    busy = true;
    error = '';
    typed = '';
    const target = selected();
    try {
      let result = await post<ScopeRestore>(`${base}/restores`, { ...target, dryRun: true });
      while (result.state === 'running' && operation === current) {
        await new Promise((resolve) => setTimeout(resolve, 500));
        if (operation !== current) return;
        result = await get<ScopeRestore>(`${base}/restores/${result.id}`);
      }
      if (operation !== current) return;
      if (result.state !== 'done') throw new Error('The preview was interrupted. Try previewing again.');
      preview = result;
    } catch (e) {
      if (current === operation) error = e instanceof Error ? e.message : 'Could not preview the restore.';
    } finally {
      if (current === operation) busy = false;
    }
  }

  async function restore() {
    if (typed !== confirmation || !preview || restorable < 1) return;
    const current = ++operation;
    error = '';
    busy = true;
    try {
      const job = await post<ScopeRestore>(`${base}/restores`, { ...selected(), preview: preview.id });
      onrun(job);
      if (operation === current) open = false;
    } catch (e) {
      if (operation === current) error = e instanceof ApiError ? e.message : 'Could not start the restore.';
    } finally {
      if (operation === current) busy = false;
    }
  }
</script>

<Dialog bind:open title="Restore to a time">
  {#if step === 1}
    <label class="field">
      <span class="label">Snapshot set</span>
      <select bind:value={chosen}>
        <option value="">Pick a date and time</option>
        {#each sets as set (set.id)}
          {#if set.state === 'done'}
            <option value={set.id}>{setName(set)}</option>
          {/if}
        {/each}
      </select>
    </label>
    {#if !chosen}
      <label class="field">
        <span class="label">Date and time</span>
        <input type="datetime-local" bind:value={date} {min} {max} required />
      </label>
    {/if}
  {:else if step === 2}
    <h3>Preview</h3>
    {#if busy}
      <p role="status">Finding restore points…</p>
    {:else if preview}
      <p>{restorable} to restore · {preview.totals.unchanged} unchanged · {preview.totals.skipped} skipped · {preview.totals.failed} failed</p>
      {#if server}
        <ul aria-label="Skipped stores by reason">
          {#each Object.entries(preview.totals.skippedByReason) as [reason, count] (reason)}
            <li>{count} · {scopeReason(reason)}</li>
          {/each}
        </ul>
        {#if preview.nextCursor}<p class="caption">Showing the first 100 stores.</p>{/if}
      {/if}
      <div class="preview">
        <table aria-label="Restore preview">
          <thead><tr><th scope="col">Store</th><th scope="col">Goes back to</th><th scope="col">Note</th></tr></thead>
          <tbody>
            {#each preview.stores as row (row.storeId)}
              <tr>
                <td>
                  {#if row.reason === 'shared'}
                    <a href="/snapshots?store={row.storeId}">{row.name}</a>
                  {:else}
                    {row.name}
                  {/if}
                </td>
                <td>{scopePickTime(row, preview.target.at)}</td>
                <td>{row.state === 'unchanged' ? 'Nothing has changed since then.' : row.reason ? scopeReason(row.reason) : row.bringsBackForgotten ? 'Brings back forgotten memories.' : ''}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      {#if includeForgotten || forgotten > 0}
        <label class="checkline">
          <input type="checkbox" checked={includeForgotten} onchange={(e) => void previewRestore(e.currentTarget.checked)} />
          {includeForgotten ? 'Also bring back forgotten memories' : `Also restore the ${forgotten} ${forgotten === 1 ? 'store' : 'stores'} where this brings back forgotten memories.`}
        </label>
      {/if}
    {/if}
  {:else}
    <h3>Confirm restore</h3>
    <p>Each store goes back to its last save at or before the time you picked. You can undo this from Restores.</p>
    <label class="field">
      <span class="label">Type <strong>{confirmation}</strong> to confirm</span>
      <input type="text" bind:value={typed} autocomplete="off" spellcheck={false} />
    </label>
  {/if}
  {#if error}<p class="field-error" role="alert">{error}</p>{/if}
  {#snippet actions()}
    <button type="button" class="btn-secondary" onclick={() => (open = false)}>Cancel</button>
    {#if step > 1}<button type="button" class="btn-secondary" disabled={busy} onclick={() => { step--; error = ''; if (step === 1) { preview = null; includeForgotten = false; } }}>Back</button>{/if}
    {#if step === 1}
      <button type="button" class="btn-primary" disabled={!validTarget} onclick={() => void previewRestore(false)}>Preview</button>
    {:else if step === 2}
      {#if error}
        <button type="button" class="btn-primary" disabled={busy} onclick={() => void previewRestore()}>Try again</button>
      {:else}
        <button type="button" class="btn-primary" disabled={busy || restorable === 0} onclick={() => (step = 3)}>Continue</button>
      {/if}
    {:else}
      <button type="button" class="btn-danger" disabled={busy || typed !== confirmation || restorable === 0} onclick={restore}>
        Restore {restorable} {restorable === 1 ? 'store' : 'stores'}
      </button>
    {/if}
  {/snippet}
</Dialog>

<style>
  .preview { overflow: auto; max-height: 40vh; }
  table { width: 100%; border-collapse: collapse; text-align: left; }
  th, td { padding: .45rem .5rem; border-bottom: var(--hairline) solid var(--color-border); }
  .checkline { display: flex; align-items: baseline; gap: .5rem; margin-top: .7rem; }
</style>
