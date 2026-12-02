<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- App overview: figures from the Store shape, the key list from GET /v1/stores/{id}/keys.
     Both are control routes, so the app's container is not woken. On a server, its settings:
     whether it runs in a container of its own. -->
<script lang="ts">
  import { DropdownMenu } from 'bits-ui';
  import { createQuery } from '@tanstack/svelte-query';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import Screen from '$lib/components/Screen.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import Banner from '$lib/components/Banner.svelte';
  import CopyField from '$lib/components/CopyField.svelte';
  import Dialog from '$lib/components/Dialog.svelte';
  import Icon from '$lib/components/Icon.svelte';
  import AppNameDialog from '$lib/components/AppNameDialog.svelte';
  import IsolatedCheck from '$lib/components/IsolatedCheck.svelte';
  import LoadFailed from '$lib/components/LoadFailed.svelte';
  import Loading from '$lib/components/Loading.svelte';
  import MemberDialogs, { type MemberAction } from '$lib/components/MemberDialogs.svelte';
  import { keysQuery, liveKey, storeDetailQuery, storesQuery } from '$lib/queries';
  import { store } from '$lib/store.svelte';
  import { session } from '$lib/session.svelte';
  import { ApiError, del, downloadExport, get, patch, post } from '$lib/api/client';
  import type { SnapshotList, Store } from '$lib/api/shapes';
  import { queryClient } from '$lib/query';
  import { ago, bytes, count, days, daysUntil, longDate, ms } from '$lib/format';
  import { KEYS_ELSEWHERE, SNAPSHOTS } from '$lib/sentences';
  import { canManageApp, KEYS_STOPPED, lostAppAccess, ROLE_LABEL, shareApp, sharedAppDeletion, SHARING_UNAVAILABLE } from '$lib/sharing';
  import { appConnect } from '$lib/setup';

  const id = $derived(page.params.id ?? '');
  let memberAction = $state<MemberAction | null>(null);
  let memberActionFor = $state<string | null>(null);
  const stores = storesQuery(() => !!memberAction);
  const listed = $derived(stores.data?.find((s) => s.id === id));
  const detail = storeDetailQuery(() => (listed?.kind === 'app' ? id : null));
  const app = $derived(listed ? detail.data ?? listed : undefined);
  const accessLost = $derived(detail.error instanceof ApiError && detail.error.code === 'not_found');
  const deleted = $derived(app?.status === 'deleted');
  const keys = keysQuery(() => (app && !deleted ? id : null));
  const live = $derived((keys.data ?? []).filter((k) => liveKey(k)));
  const own = $derived(!session.remoteLocal && app?.role === 'owner');
  const manage = $derived(!session.remoteLocal && canManageApp(app?.role));
  const sharingAvailable = $derived(!!session.server && session.signInOn);
  const soonCount = $derived(live.filter((k) => daysUntil(k.expiresAt) <= 14).length);
  let renaming = $state(false);
  let deleting = $state(false);
  let sharing = $state(false);
  let confirm = $state('');
  let busy = $state(false);
  let error = $state<string | null>(null);
  const undoDays = $derived(session.value?.softDeleteDays ?? 7);
  // Kept snapshots go with the app once its undo time is over. Where the snapshot list
  // cannot be read, the dialog says nothing of them.
  const snapshots = createQuery(() => ({
    queryKey: ['snapshots', id],
    queryFn: () => get<SnapshotList>(`/v1/stores/${id}/snapshots`),
    enabled: deleting && !!id,
    retry: false,
  }));
  const kept = $derived(snapshots.data?.limits.kept ?? 0);

  const connect = $derived(
    appConnect({ server: !!session.server, remoteLocal: session.remoteLocal, publicUrl: session.value?.publicUrl ?? null, mcpUrl: session.value?.mcpUrl ?? null }),
  );

  function openIn(path: string) {
    store.set(id);
    goto(path);
  }
  function openDelete() {
    confirm = '';
    error = null;
    deleting = true;
  }
  async function refresh(target = id) {
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ['stores'] }),
      queryClient.invalidateQueries({ queryKey: ['store-detail', target] }),
      queryClient.invalidateQueries({ queryKey: ['members', target] }),
      queryClient.invalidateQueries({ queryKey: ['app-changes', target] }),
    ]);
  }
  const toggleShare = () =>
    act(async () => {
      const target = id;
      const next = !app?.shared;
      const updated = await patch<Store>(`/v1/stores/${target}`, { shared: next });
      queryClient.setQueryData<Store[]>(['stores'], (items) => items?.map((s) => s.id === target ? updated : s));
      queryClient.setQueryData<Store>(['store-detail', target], updated);
      if (id === target) {
        sharing = false;
        if (next) {
          memberActionFor = target;
          memberAction = { kind: 'add' };
        }
      }
      await refresh(target);
    });
  async function act(fn: () => Promise<void>) {
    busy = true;
    error = null;
    try {
      await fn();
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Could not do that.';
    } finally {
      busy = false;
    }
  }
  const undo = () =>
    act(async () => {
      await post(`/v1/stores/${id}/undelete`);
      await refresh();
    });
  const remove = () =>
    act(async () => {
      await del(`/v1/stores/${id}`);
      deleting = false;
      if (store.id === id) store.gone();
      await refresh();
    });
  const exportFirst = () => act(() => downloadExport(id, `knoggin-${app?.name ?? 'app'}.jsonl`));
  // The checkbox follows the saved value; a refused change puts it back.
  let isolated = $derived(app?.isolated ?? false);
  const setIsolated = (on: boolean) =>
    act(async () => {
      isolated = on;
      try {
        await patch(`/v1/stores/${id}`, { isolated: on });
      } catch (e) {
        isolated = !on;
        throw e;
      }
      await refresh();
    });
</script>

<Screen title="App overview">
  <PageHeader title={app?.name ?? 'App'} pageTitle="App overview" meta={app?.id} crumb={{ href: '/apps', label: 'Apps' }} />
  {#if stores.isPending}
    <Loading />
  {:else if stores.isError}
    <LoadFailed error={stores.error} onretry={() => stores.refetch()} />
  {:else if accessLost}
    <div class="empty"><p>{lostAppAccess(app?.name ?? 'this app')}</p><a class="btn-secondary" href="/apps">Back to Apps</a></div>
  {:else if !app || app.kind !== 'app'}
    <div class="empty"><p>No app with this ID.</p><a class="btn-secondary" href="/apps">Back to Apps</a></div>
  {:else}
    {#if deleted}
      <Banner warn title={app.shared ? `${sharedAppDeletion(app, app.deleteAfter ? longDate(app.deleteAfter) : 'the scheduled date')}.` : `Scheduled for deletion in ${days(daysUntil(app.deleteAfter))}.`} text="Its keys are turned off and agents cannot reach it. After that the store and its encryption key are removed for good.">
        {#snippet action()}{#if own}<button type="button" class="btn-secondary btn-small" disabled={busy} onclick={undo}>Undo delete</button>{/if}{/snippet}
      </Banner>
    {:else}
      <div class="toolbar">
        <button type="button" class="btn-primary" onclick={() => openIn('/map')}>Open memories</button>
        {#if canManageApp(app.role)}<button type="button" class="btn-secondary" onclick={() => (renaming = true)}>Rename</button>{/if}
        {#if own && sharingAvailable && !app.shared}
          <button type="button" class="btn-secondary" disabled={!detail.data} onclick={() => ((error = null), (sharing = true))}>Share this app</button>
        {/if}
        {#if own}
          <DropdownMenu.Root>
            <DropdownMenu.Trigger class="btn-secondary square" aria-label="More actions"><Icon name="more" /></DropdownMenu.Trigger>
            <DropdownMenu.Portal>
              <DropdownMenu.Content class="menu" sideOffset={4} align="start">
                <DropdownMenu.Item class="menu-item danger" onSelect={openDelete}>Delete app…</DropdownMenu.Item>
              </DropdownMenu.Content>
            </DropdownMenu.Portal>
          </DropdownMenu.Root>
        {/if}
      </div>
    {/if}
    {#if error && !deleting && !sharing}<p class="field-error" role="alert">{error}</p>{/if}
    {#if detail.isError}<LoadFailed error={detail.error} onretry={() => detail.refetch()} />{/if}
    {#if app.keysStopped && !deleted}<Banner warn title={KEYS_STOPPED} />{/if}
    {#if app.shared && sharingAvailable}
      <div class="toolbar">
        <Icon name="users" />
        <span>{app.people === undefined ? 'Shared app' : `Shared with ${app.people} ${app.people === 1 ? 'person' : 'people'}`}</span>
        <span class="tag">{ROLE_LABEL[app.role]}</span>
        <a class="btn-secondary" href="/apps/{id}/members">Members</a>
      </div>
    {:else if !sharingAvailable}
      <p class="caption">{SHARING_UNAVAILABLE}</p>
    {/if}

    <section class="card" aria-label="Store">
      <div class="tiles">
        <div class="tile"><span class="tl">Memories</span><span class="tv">{count(app.memoryCount)}</span><span class="tc">{app.namespaceCount} {app.namespaceCount === 1 ? 'namespace' : 'namespaces'}</span></div>
        <div class="tile">
          <span class="tl">API keys</span><span class="tv">{deleted ? 'Off' : keys.data ? live.length : '…'}</span>
          <span class="tc">{deleted ? 'until restored' : soonCount ? `${soonCount} ${soonCount === 1 ? 'expires' : 'expire'} soon` : 'none expiring soon'}</span>
        </div>
        <div class="tile">
          <span class="tl">Last write</span><span class="tv">{app.lastWriteAt ? ago(ms(app.lastWriteAt)) : 'Never'}</span>
          <span class="tc">{app.lastWriteClient ?? (app.lastWriteAt ? 'no agent name' : 'no agent yet')}</span>
        </div>
        <div class="tile">
          <span class="tl">Created</span><span class="tv">{new Date(app.createdAt).toLocaleDateString('en-US', { month: 'short', day: 'numeric' })}</span>
          <span class="tc">{new Date(app.createdAt).getFullYear()}</span>
        </div>
      </div>
    </section>

    {#if session.server && !deleted && (own || app.shared)}
      <section class="card" aria-label="Settings">
        <div class="card-head"><h2 class="card-title">Settings</h2></div>
        <!-- A shared app always runs on its own; the server refuses the change. -->
        <IsolatedCheck id="app-isolated" checked={isolated || app.shared} disabled={busy || app.shared || !own} onchange={setIsolated} />
        {#if own && sharingAvailable && app.shared && app.people === 1}
          <button type="button" class="btn-secondary" onclick={() => ((error = null), (sharing = true))}>Stop sharing</button>
        {:else if own && sharingAvailable && app.shared && (app.people ?? 0) > 1}
          <p class="caption">Remove everyone else before you can stop sharing.</p>
        {/if}
      </section>
    {/if}

    <div class="row">
      <section class="card wide" aria-label="API keys">
        <div class="card-head">
          <h2 class="card-title">API keys</h2>
          {#if !deleted}<button type="button" class="link small" onclick={() => openIn('/keys')}>{manage ? 'Manage keys' : 'View keys'}</button>{/if}
        </div>
        {#if deleted}
          <p class="muted">Keys are turned off while the app is scheduled for deletion.</p>
        {:else if keys.data && !live.length}
          <p class="muted">{manage ? 'No keys yet. Create one to connect an agent.' : 'No keys yet.'}</p>
        {/if}
        {#if session.remoteLocal}<p class="caption">{KEYS_ELSEWHERE}</p>{/if}
        {#if !deleted}
          {#each live.slice(0, 4) as k (k.id)}
            {@const left = daysUntil(k.expiresAt)}
            <div class="fade-row">
              <span class="fade-text">{k.name}</span><span class="mono small muted">knoggin_live_{k.prefix}…</span>
              <span class="tags">{#each k.permissions.includes('memory:write') ? ['Read', 'Write'] : ['Read only'] as p (p)}<span class="tag">{p}</span>{/each}</span>
              <span class={left <= 14 ? 'tag warn' : 'val mono small'}>in {left} d</span>
            </div>
          {/each}
        {/if}
      </section>
      {#if !deleted}
        <section class="card narrow" aria-label="Connect an agent">
          <div class="card-head"><h2 class="card-title">Connect an agent</h2></div>
          <div class="stack">
            <p class="caption">{connect.text}</p>
            <CopyField value={connect.env} stacked />
            <button type="button" class="link small start" onclick={() => openIn('/setup')}>Setup steps for each agent</button>
          </div>
        </section>
      {/if}
    </div>

    <AppNameDialog bind:open={renaming} {app} />
    <Dialog bind:open={sharing} title={app.shared ? 'Stop sharing this app?' : 'Share this app?'}>
      {#if app.shared}
        <p class="dialog-text">This app’s storage will count toward your allowance again.</p>
        {#if app.unsharingExceedsQuota}<p class="field-error">This puts you over your storage allowance.</p>{/if}
      {:else}
        <p class="dialog-text">{shareApp(app.sharedAppLimit ? bytes(app.sharedAppLimit).replace(/ ([KMGT])B$/, ' $1iB') : null)}</p>
      {/if}
      {#if error}<span class="field-error" role="alert">{error}</span>{/if}
      {#snippet actions()}
        <button type="button" class="btn-secondary" onclick={() => (sharing = false)}>Cancel</button>
        <button type="button" class="btn-primary" disabled={busy || !own} onclick={toggleShare}>{app.shared ? 'Stop sharing' : 'Share app'}</button>
      {/snippet}
    </Dialog>
    <Dialog bind:open={deleting} title="Delete {app.name}?" alert>
      {#if app.shared}
        {#if app.people !== undefined && keys.data}
          <p class="dialog-text">This stops access for {app.people} {app.people === 1 ? 'person' : 'people'} and turns off {live.length} {live.length === 1 ? 'key' : 'keys'} at once.</p>
          <label class="field"><span class="label">Type the app’s name to confirm</span><input class="input" autocomplete="off" bind:value={confirm} /></label>
        {:else if detail.isError || keys.isError}
          <LoadFailed error={detail.error ?? keys.error} onretry={() => Promise.all([detail.refetch(), keys.refetch()])} />
        {:else}
          <Loading />
        {/if}
      {:else}
        <p class="dialog-text">Its {count(app.memoryCount)} memories and {live.length} {live.length === 1 ? 'key' : 'keys'} stop working now.</p>
      {/if}
      <p class="dialog-text">You can undo this for {days(undoDays)}. After that the store and its encryption key are removed for good.</p>
      {#if kept}<p class="dialog-text">{SNAPSHOTS.keptGoToo(kept, undoDays)}</p>{/if}
      <button type="button" class="link small start" disabled={busy} onclick={exportFirst}>Export first</button>
      {#if error}<span class="field-error" role="alert">{error}</span>{/if}
      {#snippet actions()}
        <button type="button" class="btn-secondary" onclick={() => (deleting = false)}>Keep app</button>
        <button type="button" class="btn-danger" disabled={busy || !own || (app.shared && (app.people === undefined || !keys.data || confirm !== app.name))} onclick={remove}>Delete app</button>
      {/snippet}
    </Dialog>
  {/if}
</Screen>

<MemberDialogs storeId={id} appName={app?.name ?? ''} bind:action={memberAction}
  allowed={(next) => next.kind === 'add' && memberActionFor === id && sharingAvailable && !accessLost
    && !!listed?.shared && listed.status === 'active' && canManageApp(listed.role)}
  ondone={() => refresh()} />

<style>
  .start {
    align-self: flex-start;
  }
</style>
