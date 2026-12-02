<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Snapshots of one store: the current store, or `?store=<id>`. Snapshot now, keep, rename,
     notes, delete with its 24-hour undo, and restore with cancel and undo. Every action is
     a control route; a restore polls the list until it ends. -->
<script lang="ts">
  import { DropdownMenu } from 'bits-ui';
  import { createQuery } from '@tanstack/svelte-query';
  import { page } from '$app/state';
  import Screen from '$lib/components/Screen.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import Banner from '$lib/components/Banner.svelte';
  import Dialog from '$lib/components/Dialog.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import LoadFailed from '$lib/components/LoadFailed.svelte';
  import Loading from '$lib/components/Loading.svelte';
  import { ApiError, del, get, patch, post } from '$lib/api/client';
  import type { Restore, Snapshot, SnapshotList } from '$lib/api/shapes';
  import { queryClient } from '$lib/query';
  import { storesQuery } from '$lib/queries';
  import { store } from '$lib/store.svelte';
  import { session } from '$lib/session.svelte';
  import { ago, bytes, dayMonth, dayMonthTime, days, ms } from '$lib/format';
  import { cleanupDelayed, restoreFailed, snapshotRefusal, SNAPSHOTS, type Named } from '$lib/sentences';
  import { chips, controls, displayName, isStoreId, keptTitle, roleOf, staysText, whoText, withFolds } from '$lib/snapshots';
  import { restoreForEveryone } from '$lib/sharing';

  const DAY = 86_400_000;
  const stores = storesQuery();
  const asked = $derived(page.url.searchParams.get('store'));
  /** The store, or `null` for a `?store=` that is not a store ID: no request is built from it. */
  const id = $derived(asked === null ? store.id : isStoreId(asked) ? asked : null);
  const current = $derived(stores.data?.find((s) => s.id === id));
  const storeName = $derived(current?.kind === 'personal' ? 'Personal store' : (current?.name ?? 'This store'));
  const role = $derived(roleOf({ local: !!session.local, remoteLocal: session.remoteLocal, role: current?.role, isAdmin: session.isAdmin }));
  const can = $derived(controls(role));
  const retention = $derived(session.value?.retentionDays ?? 7);
  const base = $derived(`/v1/stores/${id}`);

  const running = (r: Restore | null | undefined) => r?.state === 'waiting' || r?.state === 'running';
  const list = createQuery(() => ({
    queryKey: ['snapshots', id],
    queryFn: () => get<SnapshotList>(`/v1/stores/${id}/snapshots`),
    enabled: !!id,
    refetchInterval: (q: { state: { data?: SnapshotList } }) => (running(q.state.data?.restore) ? 1_000 : false),
  }));
  const data = $derived(list.data);
  const rows = $derived(data ? withFolds(data.items, data.folded) : []);
  /** The points of each folded hour that has been opened, for this store only. */
  let hours = $derived.by<Record<string, Snapshot[] | 'loading'>>(() => {
    void id;
    return {};
  });
  const all = $derived([...(data?.items ?? []), ...Object.values(hours).flatMap((h) => (h === 'loading' ? [] : h))]);
  const byId = (sid: string | null | undefined) => all.find((s) => s.id === sid);
  const refresh = async () => {
    hours = {};
    await queryClient.invalidateQueries({ queryKey: ['snapshots', id] });
  };
  async function openHour(hour: string) {
    if (hours[hour]) {
      const { [hour]: _, ...rest } = hours;
      hours = rest;
      return;
    }
    hours = { ...hours, [hour]: 'loading' };
    const from = id;
    let items: Snapshot[] | null = null;
    try {
      items = (await get<SnapshotList>(`${base}/snapshots`, { query: { hour } })).items;
    } catch {
      /* the fold stays closed */
    }
    // Another store was opened meanwhile: its folds are its own.
    if (from !== id) return;
    const { [hour]: _, ...rest } = hours;
    hours = items ? { ...rest, [hour]: items } : rest;
  }

  // The banners.
  const restore = $derived(data?.restore ?? null);
  const target = $derived(restore ? byId(restore.target.snapshot) : undefined);
  const targetName = $derived(target ? displayName(target) : (restore?.target.snapshot ?? ''));
  const targetTime = $derived(restore?.stores[0]?.snapshot.takenAt ?? target?.takenAt ?? null);
  const before = $derived(restore?.state === 'done' ? byId(restore.before) : undefined);
  const oldestManual = $derived(
    (data?.items ?? [])
      .filter((s) => s.kind === 'manual' && s.stays === 'until' && s.staysUntil)
      .map((s) => s.staysUntil as string)
      .sort()[0] ?? null,
  );

  // The row actions.
  let busyId = $state<string | null>(null);
  let rowError = $state<{ id: string; text: string } | null>(null);
  const refusal = (e: unknown) => (e instanceof ApiError ? (snapshotRefusal(e.reason) ?? e.message) : 'Could not do that.');
  async function rowAct(s: Snapshot, fn: () => Promise<unknown>) {
    busyId = s.id;
    rowError = null;
    try {
      await fn();
      await refresh();
    } catch (e) {
      rowError = { id: s.id, text: refusal(e) };
    } finally {
      busyId = null;
    }
  }
  const one = (s: Snapshot) => `${base}/snapshots/${encodeURIComponent(s.id)}`;
  const keep = (s: Snapshot) => rowAct(s, () => patch(one(s), { kept: true }));
  const release = (s: Snapshot) => (s.releaseRemoves ? show('release', s) : rowAct(s, () => patch(one(s), { kept: false })));
  const undelete = (s: Snapshot) => rowAct(s, () => patch(one(s), { deleted: false }));
  const copyId = (s: Snapshot) => navigator.clipboard.writeText(s.id).catch(() => undefined);
  let cancelError = $state<string | null>(null);
  async function cancel() {
    cancelError = null;
    try {
      await del(`${base}/restore`);
      await refresh();
    } catch (e) {
      cancelError = refusal(e);
    }
  }

  // The dialogs: one at a time.
  type Mode = 'now' | 'rename' | 'note' | 'delete' | 'release' | 'restore' | 'undo' | 'details';
  let open = $state(false);
  let mode = $state<Mode>('now');
  let chosen = $state<Snapshot | null>(null);
  let text = $state('');
  let note = $state('');
  let keepIt = $state(false);
  let undoForgets = $state(false);
  let busy = $state(false);
  let error = $state<string | null>(null);
  let unchanged = $state<Named | null>(null);
  let defaultName = '';
  /** "Hold until" of the before-restore snapshot a restore leaves, fixed when the dialog opens. */
  let heldUntil = $state('');
  let removedAt = $state('');
  function show(m: Mode, s: Snapshot | null = null) {
    mode = m;
    chosen = s;
    error = null;
    unchanged = null;
    undoForgets = false;
    keepIt = false;
    const now = Date.now();
    defaultName = `Manual, ${dayMonthTime(now)}`;
    text = m === 'now' ? defaultName : s ? displayName(s) : '';
    note = m === 'now' ? '' : (s?.note ?? '');
    heldUntil = dayMonth(now + retention * DAY);
    removedAt = dayMonthTime(now + DAY);
    open = true;
  }
  async function submit(fn: () => Promise<boolean | void>) {
    busy = true;
    error = null;
    try {
      if ((await fn()) !== false) open = false;
      await refresh();
    } catch (e) {
      error = refusal(e);
    } finally {
      busy = false;
    }
  }
  const snapshotNow = () =>
    submit(async () => {
      const name = text.trim();
      const s = await post<Snapshot>(`${base}/snapshots`, {
        name: name && name !== defaultName ? name : undefined,
        note: note.trim() || undefined,
        keep: keepIt || undefined,
      });
      if (s.created !== false) return true;
      unchanged = SNAPSHOTS.unchanged(displayName(s));
      return false;
    });
  const rename = () => submit(() => patch(one(chosen!), { name: text.trim() || null }));
  const editNote = () => submit(() => patch(one(chosen!), { note: note.trim() || null }));
  const remove = () => submit(() => del(one(chosen!)));
  const confirmRelease = () => submit(() => patch(one(chosen!), { kept: false }));
  const doRestore = () =>
    submit(() =>
      mode === 'undo'
        ? post(`${base}/restore/undo`, { restore: restore!.id, undoForgets: undoForgets || undefined })
        : post(`${base}/restore`, { snapshot: chosen!.id, undoForgets: undoForgets || undefined }),
    );
  const title = $derived.by(() => {
    const s = chosen;
    switch (mode) {
      case 'now':
        return 'Snapshot now';
      case 'rename':
        return 'Rename snapshot';
      case 'note':
        return 'Edit note';
      case 'delete':
        return s ? SNAPSHOTS.deleteTitle(displayName(s)) : '';
      case 'release':
        return 'Stop keeping it?';
      case 'details':
        return s ? displayName(s) : '';
      default:
        return s ? SNAPSHOTS.restoreTitle(storeName, displayName(s), dayMonthTime(s.takenAt)) : '';
    }
  });
  const forgottenAt = $derived(data?.pendingForget?.at ? dayMonthTime(data.pendingForget.at) : null);
</script>

{#snippet named(parts: Named)}{#each parts as p, i (i)}{#if i % 2}<em>{p}</em>{:else}{p}{/if}{/each}{/snippet}

{#snippet finished(r: Restore)}
  {#if r.finishedAt}<span class="path" title={new Date(r.finishedAt).toLocaleString()}>Finished {ago(ms(r.finishedAt))}</span>{/if}
{/snippet}

{#snippet snapshotRow(s: Snapshot, folded: boolean)}
  {@const kept = keptTitle(s)}
  <div class="trow" role="row" aria-label={displayName(s)}>
    <span role="cell" class="cell-main">
      <span class="name">{displayName(s)}</span>
      {#if s.note}<span class="note">{s.note}</span>{/if}
      {#if chips(s).length}
        <span class="tags">{#each chips(s) as c (c)}<span class="tag" title={c === 'Kept' ? kept : undefined}>{c}</span>{/each}</span>
      {/if}
    </span>
    <span role="cell" class="val" title={new Date(s.takenAt).toLocaleString()}>{ago(ms(s.takenAt))}</span>
    <span role="cell" class="val num">{bytes(s.restoreBytes)}</span>
    <span role="cell" class="stays">{folded && s.stays === 'thinning' ? 'may thin out at any time' : staysText(s)}</span>
    {#if can.manage}
      <span role="cell" class="actions">
        {#if s.stays !== 'latest'}
          <button type="button" class="btn-secondary btn-small" disabled={busyId === s.id || running(restore)} onclick={() => show('restore', s)}>Restore</button>
        {/if}
        {#if s.kept}
          <button type="button" class="btn-secondary btn-small" disabled={busyId === s.id} onclick={() => release(s)}>Stop keeping</button>
        {:else}
          <button type="button" class="btn-secondary btn-small" disabled={busyId === s.id} onclick={() => keep(s)}>Keep</button>
        {/if}
        <DropdownMenu.Root>
          <DropdownMenu.Trigger class="icon-btn" aria-label="More for {displayName(s)}"><Icon name="more" /></DropdownMenu.Trigger>
          <DropdownMenu.Portal>
            <DropdownMenu.Content class="menu" sideOffset={4} align="end">
              {#if can.text}
                <DropdownMenu.Item class="menu-item" onSelect={() => show('rename', s)}>Rename…</DropdownMenu.Item>
                <DropdownMenu.Item class="menu-item" onSelect={() => show('note', s)}>Edit note…</DropdownMenu.Item>
              {/if}
              {#if s.stays === 'removing' && (s.removeBecause === 'deleted' || s.removeBecause === 'released')}
                <DropdownMenu.Item class="menu-item" onSelect={() => undelete(s)}>Undo delete</DropdownMenu.Item>
              {:else if s.stays !== 'latest' && s.stays !== 'removing'}
                <DropdownMenu.Item class="menu-item danger" onSelect={() => show('delete', s)}>Delete…</DropdownMenu.Item>
              {/if}
              <DropdownMenu.Item class="menu-item" onSelect={() => show('details', s)}>Details</DropdownMenu.Item>
              <DropdownMenu.Item class="menu-item" onSelect={() => copyId(s)}>Copy ID</DropdownMenu.Item>
            </DropdownMenu.Content>
          </DropdownMenu.Portal>
        </DropdownMenu.Root>
        {#if rowError?.id === s.id}<span class="field-error" role="alert">{rowError.text}</span>{/if}
      </span>
    {/if}
  </div>
{/snippet}

<Screen title="Snapshots">
  <PageHeader title="Snapshots" meta={storeName} />
  <div class="toolbar">
    <p class="lede">{SNAPSHOTS.intro(days(retention))}</p>
    {#if can.manage && id}<div class="end"><button type="button" class="btn-primary" onclick={() => show('now')}>Snapshot now</button></div>{/if}
  </div>
  {#if !can.manage}<p class="caption">{SNAPSHOTS.lookOnly}</p>{/if}

  {#if asked !== null && !id}
    <div class="empty"><p>No store with this ID.</p></div>
  {:else if list.isPending}
    <Loading />
  {:else if list.isError || !data}
    <LoadFailed error={list.error} onretry={() => list.refetch()} />
  {:else}
    {#if restore && running(restore)}
      <Banner role="status">
        <span>{@render named(SNAPSHOTS.restoring(targetName, targetTime ? dayMonthTime(targetTime) : ''))}</span>
        {#if cancelError}<span class="field-error" role="alert">{cancelError}</span>{/if}
        {#snippet action()}{#if can.manage}<button type="button" class="btn-secondary btn-small" onclick={cancel}>Cancel</button>{/if}{/snippet}
      </Banner>
    {:else if restore?.state === 'done'}
      <Banner role="status">
        <span>
          {@render named(
            SNAPSHOTS.restored(
              targetName,
              targetTime ? dayMonthTime(targetTime) : '',
              whoText(restore.requestedBy),
              before?.staysUntil ? { name: displayName(before), until: dayMonth(before.staysUntil) } : undefined,
            ),
          )}
        </span>
        {@render finished(restore)}
        {#snippet action()}{#if can.manage && before}<button type="button" class="btn-secondary btn-small" onclick={() => show('undo', before)}>Undo restore</button>{/if}{/snippet}
      </Banner>
    {:else if restore?.state === 'failed'}
      <Banner warn role="alert" text={restoreFailed(restore.reason)}>{@render finished(restore)}</Banner>
    {:else if restore?.state === 'expired'}
      <Banner warn role="alert"><span>{@render named(SNAPSHOTS.expired(targetName))}</span>{@render finished(restore)}</Banner>
    {/if}
    {#if data.pendingForget}
      <Banner warn text={SNAPSHOTS.forgetWaiting(forgottenAt, dayMonthTime(data.pendingForget.removesOlderAt))} />
    {/if}
    {#if data.forgetCleanup?.overdue}
      <Banner warn text={cleanupDelayed(data.forgetCleanup.reason)} />
    {/if}
    {#if data.limits.manual >= data.limits.manualMax}
      <Banner warn text={SNAPSHOTS.manualLimit(data.limits.manualMax, oldestManual ? dayMonth(oldestManual) : 'the oldest expires')} />
    {/if}

    {#if !rows.length}
      <div class="empty"><p>{SNAPSHOTS.empty}</p></div>
    {:else}
      <div class="card table-card">
        <div class="table-scroll">
          <div class="table snaps-table" class:look={!can.manage} role="table" aria-label="Snapshots">
            <div class="thead" role="row">
              <span role="columnheader">Snapshot</span><span role="columnheader">Taken</span><span role="columnheader" class="num" title="Size to restore">Size</span><span role="columnheader">Stays</span>
              {#if can.manage}<span role="columnheader"><span class="visually-hidden">Actions</span></span>{/if}
            </div>
            {#each rows as row (row.kind === 'fold' ? `h${row.hour}` : row.snapshot.id)}
              {#if row.kind === 'snapshot'}
                {@render snapshotRow(row.snapshot, false)}
              {:else}
                {@const opened = hours[row.hour]}
                <div class="trow fold" role="row">
                  <span role="cell">
                    <button type="button" class="btn-secondary btn-small" aria-expanded={!!opened} onclick={() => openHour(row.hour)}>
                      {row.count} more {row.count === 1 ? 'point' : 'points'} this hour
                    </button>
                  </span>
                </div>
                {#if opened && opened !== 'loading'}
                  {#each opened as s (s.id)}{@render snapshotRow(s, true)}{/each}
                {/if}
              {/if}
            {/each}
          </div>
        </div>
      </div>
    {/if}
  {/if}
</Screen>

<Dialog bind:open {title} alert={mode === 'delete' || mode === 'release'}>
  {#if mode === 'now'}
    <form id="snap-form" class="stack" onsubmit={(e) => (e.preventDefault(), snapshotNow())}>
      {#if unchanged}
        <p>{@render named(unchanged)}</p>
      {:else}
        <div class="field"><label for="snap-name">Name</label><input class="input" id="snap-name" type="text" autocomplete="off" maxlength="64" bind:value={text} /></div>
        <div class="field"><label for="snap-note">Note</label><textarea class="input" id="snap-note" rows="3" maxlength="500" bind:value={note}></textarea></div>
        <label class="check" for="snap-keep"><input id="snap-keep" type="checkbox" bind:checked={keepIt} /><span class="t">Keep it</span></label>
      {/if}
    </form>
  {:else if mode === 'rename'}
    <form id="snap-form" class="stack" onsubmit={(e) => (e.preventDefault(), rename())}>
      <div class="field">
        <label for="snap-rename">Name</label><input class="input" id="snap-rename" type="text" autocomplete="off" maxlength="64" bind:value={text} />
        <span class="hint">Leave it empty to go back to the default name.</span>
      </div>
    </form>
  {:else if mode === 'note'}
    <form id="snap-form" class="stack" onsubmit={(e) => (e.preventDefault(), editNote())}>
      <div class="field"><label for="snap-note-edit">Note</label><textarea class="input" id="snap-note-edit" rows="4" maxlength="500" bind:value={note}></textarea></div>
    </form>
  {:else if mode === 'delete' && chosen}
    <p>{SNAPSHOTS.deleteBody(removedAt)}</p>
  {:else if mode === 'release'}
    <p>{SNAPSHOTS.stopKeeping(removedAt)}</p>
  {:else if mode === 'details' && chosen}
    <dl class="kv">
      <dt>ID</dt><dd class="mono">{chosen.id}</dd>
      <dt>Taken</dt><dd>{new Date(chosen.takenAt).toLocaleString()}</dd>
      {#if chosen.markedAt}<dt>Marked</dt><dd>{new Date(chosen.markedAt).toLocaleString()}</dd>{/if}
      <dt>Size to restore</dt><dd>{bytes(chosen.restoreBytes)}</dd>
      {#if chosen.createdBy}<dt>Made by</dt><dd>{whoText(chosen.createdBy)}</dd>{/if}
      {#if chosen.kept}<dt>Kept</dt><dd>{keptTitle(chosen)}</dd>{/if}
      <dt>Stays</dt><dd>{staysText(chosen)}</dd>
      {#if chosen.note}<dt>Note</dt><dd class="note">{chosen.note}</dd>{/if}
    </dl>
  {:else if (mode === 'restore' || mode === 'undo') && chosen}
    <ul class="points">
      {#each SNAPSHOTS.restorePoints(heldUntil) as p (p)}<li>{p}</li>{/each}
      {#if data?.people}<li>{restoreForEveryone(data.people)}</li>{/if}
    </ul>
    {#if chosen.holdsForgotten}
      <label class="check forgot" for="snap-forgets">
        <input id="snap-forgets" type="checkbox" bind:checked={undoForgets} /><span class="t">{SNAPSHOTS.bringsBack(forgottenAt)}</span>
      </label>
    {/if}
  {/if}
  {#if error}<span class="field-error" role="alert">{error}</span>{/if}
  {#snippet actions()}
    {#if mode === 'details' || unchanged}
      <button type="button" class="btn-primary" onclick={() => (open = false)}>Close</button>
    {:else}
      <button type="button" class="btn-secondary" onclick={() => (open = false)}>Cancel</button>
      {#if mode === 'now'}
        <button type="submit" form="snap-form" class="btn-primary" disabled={busy}>Snapshot now</button>
      {:else if mode === 'rename' || mode === 'note'}
        <button type="submit" form="snap-form" class="btn-primary" disabled={busy}>Save</button>
      {:else if mode === 'delete'}
        <button type="button" class="btn-danger" disabled={busy} onclick={remove}>Delete</button>
      {:else if mode === 'release'}
        <button type="button" class="btn-primary" disabled={busy} onclick={confirmRelease}>Stop keeping</button>
      {:else}
        <button type="button" class="btn-primary" disabled={busy || (!!chosen?.holdsForgotten && !undoForgets)} onclick={doRestore}>Restore</button>
      {/if}
    {/if}
  {/snippet}
</Dialog>

<style>
  .name {
    display: block;
    font-weight: var(--weight-medium);
    overflow-wrap: anywhere;
  }
  .note {
    display: block;
    color: var(--color-text-muted);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .cell-main .tags {
    margin-top: var(--space-1);
  }
  .stays {
    color: var(--color-text-2);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: flex-end;
    gap: var(--space-2);
  }
  .fold > span {
    grid-column: 1 / -1;
  }
  .points {
    margin: 0;
    padding-left: var(--space-5);
    color: var(--color-text-2);
  }
  .forgot .t {
    color: var(--color-notice-text);
  }
</style>
