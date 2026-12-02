<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script lang="ts">
  import { createInfiniteQuery, createQuery } from '@tanstack/svelte-query';
  import { page } from '$app/state';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import Dialog from '$lib/components/Dialog.svelte';
  import Loading from '$lib/components/Loading.svelte';
  import LoadFailed from '$lib/components/LoadFailed.svelte';
  import ScopeRestoreDialog from '$lib/components/ScopeRestoreDialog.svelte';
  import { ApiError, get, post, patch, del } from '$lib/api/client';
  import type { ScopeSnapshots } from '$lib/api/types/ScopeSnapshots';
  import type { ScopeRestore } from '$lib/api/types/ScopeRestore';
  import type { SnapshotSet } from '$lib/api/types/SnapshotSet';
  import type { Page, User } from '$lib/api/shapes';
  import { dayMonthTime, count } from '$lib/format';
  import { dayLabel, session, who } from '$lib/session.svelte';
  import { scopeReason, setName } from '$lib/snapshot-scopes';

  let { base, server, user, allowed }: { base: string; server: boolean; user: string | null; allowed: boolean } = $props();
  const label = $derived(server ? 'Whole server' : user ? 'User snapshots' : 'All my stores');
  const manage = $derived(allowed && !session.remoteLocal);
  const mayName = $derived(!user || user === session.value?.user?.id);
  const host = $derived(new URL(session.value?.publicUrl ?? page.url.href).hostname);
  const retention = $derived(session.value?.retentionDays ?? 7);
  let restoreOpen = $state(false);
  let selectedJob = $state<string | null>(null);
  let cursor = $state<string | null>(null);
  let error = $state('');
  type FailurePage = Pick<SnapshotSet, 'failureVersion' | 'failed' | 'failedStores' | 'nextFailureCursor'>;
  let failurePages = $state<Record<string, FailurePage>>({});
  const failuresFor = (set: SnapshotSet) => {
    const saved = failurePages[set.id];
    return saved && saved.failureVersion === set.failureVersion ? saved : set;
  };
  let busy = $state(false);

  const list = createQuery(() => ({
    queryKey: ['scope-snapshots', base],
    queryFn: () => get<ScopeSnapshots>(`${base}/snapshots`),
    enabled: allowed,
    refetchInterval: (query) =>
      query.state.data?.items.some((s) => s.state === 'running' || s.state === 'editing' || s.state === 'removing') ||
      query.state.data?.restores.some((r) => r.state === 'running') ? 800 : false,
  }));
  const currentJob = createQuery(() => ({
    queryKey: ['scope-restore', base, selectedJob, cursor],
    queryFn: () => get<ScopeRestore>(`${base}/restores/${selectedJob}`, { query: { cursor } }),
    enabled: allowed && !!selectedJob,
    refetchInterval: (q) => (q.state.data?.state === 'running' ? 800 : false),
  }));
  const users = createInfiniteQuery(() => ({
    queryKey: ['snapshot-users'],
    queryFn: ({ pageParam }) => get<Page<User>>('/v1/users', { query: { cursor: pageParam } }),
    initialPageParam: null as string | null,
    getNextPageParam: (last: Page<User>) => last.nextCursor,
    enabled: allowed && server,
  }));
  const people = $derived((users.data?.pages ?? []).flatMap((p) => p.items));
  const sets = $derived(list.data?.items ?? []);
  const restoredJobs = $derived(list.data?.restores ?? []);
  const undone = $derived(new Set(restoredJobs.filter((r) => r.state === 'done').map((r) => r.undoes).filter(Boolean)));
  let setOpen = $state(false);
  let editing = $state<SnapshotSet | null>(null);
  let removing = $state<SnapshotSet | null>(null);
  let removingOpen = $state(false);
  let name = $state('');
  let note = $state('');
  let keep = $state(false);
  let defaultName = '';
  let undoOpen = $state(false);
  let undoJob = $state<ScopeRestore | null>(null);

  const detail = (id: string) => { selectedJob = id; cursor = null; };
  const onrun = (j: ScopeRestore) => { detail(j.id); void list.refetch(); };
  const countText = (n: number) => `${count(n)} ${n === 1 ? 'store' : 'stores'}`;

  function setDialog(set: SnapshotSet | null) {
    editing = set;
    error = '';
    defaultName = set?.nameIsDefault ? setName(set) : `All stores, ${dayMonthTime(Date.now())}`;
    name = set ? setName(set) : defaultName;
    note = set?.note ?? '';
    keep = set?.kept ?? false;
    setOpen = true;
  }

  async function action(fn: () => Promise<unknown>) {
    busy = true;
    error = '';
    try {
      await fn();
      await list.refetch();
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Could not do that.';
    } finally {
      busy = false;
    }
  }

  function saveSet() {
    void action(async () => {
      const title = name.trim();
      const text = { name: title && title !== defaultName ? title : null, note: note.trim() || null };
      if (editing) {
        await patch(`${base}/snapshots/${editing.id}`, text);
      } else {
        await post(`${base}/snapshots`, { ...(mayName ? text : {}), keep });
      }
      setOpen = false;
    });
  }

  function confirmUndo(job: ScopeRestore) {
    undoJob = job;
    error = '';
    undoOpen = true;
  }

  function undo() {
    if (!undoJob) return;
    const id = undoJob.id;
    void action(async () => {
      onrun(await post<ScopeRestore>(`${base}/restores/${id}/undo`, {}));
      undoOpen = false;
    });
  }

  function resume(job: ScopeRestore) {
    void action(async () => {
      const result = job.undoes
        ? await post<ScopeRestore>(`${base}/restores/${job.undoes}/undo`, {})
        : await post<ScopeRestore>(`${base}/restores`, { ...job.target, preview: job.preview, undoForgets: job.bringsBackForgotten });
      onrun(result);
    });
  }

  function setFailureReason(reason: string) {
    if (reason === 'snapshot_limit') return 'This store has reached its snapshot limit.';
    if (reason === 'quota') return 'This store has reached its storage allowance.';
    if (reason === 'deleted') return 'This store is scheduled for deletion.';
    if (reason === 'permission_denied') return 'You can no longer manage snapshots for this store.';
    return 'Could not change snapshots for this store.';
  }

  function changeKeep(set: SnapshotSet, kept: boolean) {
    void action(async () => {
      delete failurePages[set.id];
      const result = await patch<SnapshotSet>(`${base}/snapshots/${set.id}`, { kept });
      if (kept && !result.kept && !result.failed) error = 'This set has no snapshots that can be kept.';
    });
  }

  function moreFailures(set: SnapshotSet, failureCursor: string) {
    void action(async () => {
      const prior = failuresFor(set);
      try {
        const next = await get<SnapshotSet>(`${base}/snapshots/${set.id}`, { query: { failureCursor } });
        const failedStores = [...prior.failedStores, ...next.failedStores];
        const complete = next.nextFailureCursor ? failedStores.length < next.failed : failedStores.length === next.failed;
        if (!next.failureVersion || next.failureVersion !== prior.failureVersion || next.failed !== prior.failed || !complete) {
          throw new ApiError(409, 'conflict', 'The failed stores changed. Load the snapshot set again.', 'set_failures_changed');
        }
        failurePages[set.id] = { failureVersion: next.failureVersion, failed: next.failed, failedStores, nextFailureCursor: next.nextFailureCursor };
      } catch (e) {
        if (!(e instanceof ApiError) || e.reason !== 'set_failures_changed') throw e;
        delete failurePages[set.id];
      }
    });
  }
</script>

<PageHeader title="Snapshots" meta={label} />
{#if !allowed}
  <p>Only a server admin can open these snapshots.</p>
{:else if list.isPending}
  <Loading />
{:else if list.isError || !list.data}
  <LoadFailed error={list.error} onretry={() => list.refetch()} />
{:else}
  {#if manage}
    <div class="toolbar">
      <button class="btn-primary" type="button" onclick={() => setDialog(null)}>Snapshot now</button>
      <button class="btn-secondary" type="button" onclick={() => (restoreOpen = true)}>Restore to a time…</button>
    </div>
  {/if}
  {#if error && !setOpen && !removingOpen && !undoOpen}<p class="field-error" role="alert">{error}</p>{/if}
  <section class="card scope-card" aria-label={server ? 'Users' : 'Stores'}>
    <h2 class="card-title">{server ? 'Users' : 'Stores'}</h2>
    {#if server}
      {#if users.isError}
        <LoadFailed error={users.error} onretry={() => users.refetch()} />
      {:else if users.isPending}
        <Loading />
      {:else}
        {#each people as person (person.id)}
          <div class="scope-row">
            <a href="/snapshots?user={person.id}">{who(person).text}</a>
            <span>{countText(person.appCount + 1)}</span>
            <span>Last active {dayLabel(person.lastActiveOn)}</span>
          </div>
        {/each}
        {#if users.hasNextPage}
          <button type="button" class="btn-secondary btn-small" disabled={users.isFetchingNextPage} onclick={() => void users.fetchNextPage()}>More users</button>
        {/if}
      {/if}
    {:else}
      {#each list.data.stores as row (row.storeId)}
        <div class="scope-row">
          <a href="/snapshots?store={row.storeId}">{row.name}</a>
          {#if row.shared}
            <span class="tag">Shared</span>
            <span>Restore from the app’s own screen</span>
          {:else if row.deleted}
            <span>Scheduled for deletion</span>
          {:else}
            <span>{row.latest ? dayMonthTime(row.latest) : 'No snapshot yet'}</span>
            <span>{count(row.snapshots)} {row.snapshots === 1 ? 'snapshot' : 'snapshots'} · {count(row.kept)} kept</span>
          {/if}
        </div>
      {:else}
        <p>No stores.</p>
      {/each}
    {/if}
  </section>
  <section class="card scope-card" aria-label="Snapshots of all stores">
    <h2 class="card-title">Snapshots of all stores</h2>
    {#each sets as set (set.id)}
      {@const failures = failuresFor(set)}
      <div class="scope-row">
        <div><strong>{setName(set)}</strong>{#if set.note}<p>{set.note}</p>{/if}</div>
        <span>{set.state === 'running' ? 'Taking snapshots…' : set.state === 'editing' ? 'Changing keeps…' : set.state === 'removing' ? 'Removing…' : set.state === 'interrupted' ? 'Interrupted' : countText(set.stores)}</span>
        {#if set.kept}<span class="tag">Kept</span>{:else if set.staysUntil}<span>Until {dayMonthTime(set.staysUntil)}</span>{/if}
        {#if set.failed}
          <span>{set.failed} failed</span>
          <ul aria-label="Stores that failed">
            {#each failures.failedStores as failed (failed.storeId)}
              <li><a href="/snapshots?store={failed.storeId}">{failed.name}</a> · {setFailureReason(failed.reason)}</li>
            {/each}
          </ul>
          {#if failures.nextFailureCursor}
            <button type="button" class="btn-secondary btn-small" disabled={busy}
              onclick={() => moreFailures(set, failures.nextFailureCursor!)}>More failed stores</button>
          {/if}
        {/if}
        {#if manage && set.state === 'done'}
          <div class="row-actions">
            <button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => changeKeep(set, !set.kept)}>{set.kept ? 'Stop keeping' : 'Keep'}</button>
            {#if mayName}<button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => setDialog(set)}>Edit name and note</button>{/if}
            <button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => { removing = set; removingOpen = true; error = ''; }}>Remove</button>
          </div>
        {:else if manage && set.state === 'interrupted'}
          {#if set.pendingKeep !== null}
            <button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => changeKeep(set, set.pendingKeep!)}>Retry {set.pendingKeep ? 'keeping' : 'release'}</button>
          {/if}
          {#if mayName}<button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => setDialog(set)}>Edit name and note</button>{/if}
          <button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => { removing = set; removingOpen = true; error = ''; }}>Remove</button>
        {/if}
      </div>
    {:else}
      <p>No snapshot sets yet.</p>
    {/each}
  </section>
  <section class="card scope-card" aria-label="Restores">
    <h2 class="card-title">Restores</h2>
    {#each restoredJobs as r (r.id)}
      <div class="scope-row">
        <button type="button" class="btn-secondary btn-small" onclick={() => detail(r.id)}>
          {r.undoes ? 'Undo requested' : 'Restore requested'} {dayMonthTime(r.requestedAt)}
        </button>
        <span>{r.state === 'running' ? 'Restoring…' : r.state === 'interrupted' ? 'Interrupted' : r.state === 'done' ? 'Done' : 'Failed'}</span>
        <span>{r.totals.restored} restored · {r.totals.waiting} waiting · {r.totals.skipped} skipped · {r.totals.failed} failed</span>
        {#if manage && r.state === 'done' && !undone.has(r.id) && r.totals.restored + r.totals.waiting > 0}
          <button type="button" class="btn-secondary btn-small" onclick={() => confirmUndo(r)}>Undo restore</button>
        {:else if manage && r.state === 'interrupted' && (r.preview || r.undoes)}
          <button type="button" class="btn-secondary btn-small" disabled={busy} onclick={() => resume(r)}>Resume</button>
        {/if}
      </div>
    {:else}
      <p>No restores yet.</p>
    {/each}
    {#if selectedJob}
      <div class="results">
        <div class="row-actions">
          <h3>Restore results</h3>
          <button class="btn-secondary btn-small" type="button" onclick={() => (selectedJob = null)}>Close results</button>
        </div>
        {#if currentJob.isPending}
          <Loading />
        {:else if currentJob.isError || !currentJob.data}
          <LoadFailed error={currentJob.error} onretry={() => currentJob.refetch()} />
        {:else}
          <p>{currentJob.data.totals.restored} restored · {currentJob.data.totals.waiting} waiting · {currentJob.data.totals.unchanged} unchanged · {currentJob.data.totals.skipped} skipped · {currentJob.data.totals.failed} failed</p>
          {#each currentJob.data.stores as row (row.storeId)}
            <div class="scope-row"><a href="/snapshots?store={row.storeId}">{row.name}</a><span>{row.state}</span><span>{scopeReason(row.reason)}</span></div>
          {/each}
          {#if currentJob.data.nextCursor}
            <button class="btn-secondary btn-small" type="button" onclick={() => (cursor = currentJob.data!.nextCursor)}>Next stores</button>
          {/if}
        {/if}
      </div>
    {/if}
  </section>
{/if}

<ScopeRestoreDialog bind:open={restoreOpen} {base} {sets} {server} {host} {retention} {onrun} />

<Dialog bind:open={setOpen} title={editing ? 'Edit snapshot set' : 'Snapshot now'}>
  {#if mayName}
    <label class="field"><span class="label">Name</span><input type="text" bind:value={name} maxlength={64} /></label>
    <label class="field"><span class="label">Note</span><textarea bind:value={note} maxlength={500}></textarea></label>
  {/if}
  {#if !editing}<label><input type="checkbox" bind:checked={keep} /> Keep it</label>{/if}
  {#if error}<p class="field-error" role="alert">{error}</p>{/if}
  {#snippet actions()}
    <button type="button" class="btn-secondary" onclick={() => (setOpen = false)}>Cancel</button>
    <button type="button" class="btn-primary" disabled={busy} onclick={saveSet}>{editing ? 'Save' : 'Snapshot now'}</button>
  {/snippet}
</Dialog>

<Dialog bind:open={removingOpen} title="Remove snapshot set?" alert>
  <p>{removing ? setName(removing) : ''} will be removed. Keeps made separately stay in place.</p>
  {#if error}<p class="field-error" role="alert">{error}</p>{/if}
  {#snippet actions()}
    <button type="button" class="btn-secondary" onclick={() => (removingOpen = false)}>Cancel</button>
    <button type="button" class="btn-danger" disabled={busy} onclick={() => void action(async () => { await del(`${base}/snapshots/${removing?.id}`); removingOpen = false; })}>Remove set</button>
  {/snippet}
</Dialog>

<Dialog bind:open={undoOpen} title="Undo restore?" alert>
  <p>Stores that are still waiting will be cancelled. Stores that finished go back to the snapshots they left. A later restore stays in place.</p>
  {#if error}<p class="field-error" role="alert">{error}</p>{/if}
  {#snippet actions()}
    <button type="button" class="btn-secondary" onclick={() => (undoOpen = false)}>Cancel</button>
    <button type="button" class="btn-danger" disabled={busy} onclick={undo}>Undo restore</button>
  {/snippet}
</Dialog>

<style>
  .toolbar, .row-actions { display: flex; flex-wrap: wrap; gap: .5rem; align-items: center; }
  .toolbar { justify-content: flex-end; margin-bottom: .8rem; }
  .scope-card { margin-block: .9rem; padding: 1rem; }
  .scope-row { display: flex; flex-wrap: wrap; gap: .5rem 1rem; align-items: center; border-top: var(--hairline) solid var(--color-border); padding: .6rem 0; }
  .scope-row:first-of-type { margin-top: .65rem; }
  .scope-row > :first-child { min-width: 11rem; }
  .results { border-top: var(--hairline) solid var(--color-border); padding-top: .8rem; }
</style>
