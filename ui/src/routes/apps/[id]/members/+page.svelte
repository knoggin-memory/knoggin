<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script lang="ts">
  import { createInfiniteQuery, createQuery } from '@tanstack/svelte-query';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import Screen from '$lib/components/Screen.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import Loading from '$lib/components/Loading.svelte';
  import LoadFailed from '$lib/components/LoadFailed.svelte';
  import MemberDialogs, { type MemberAction } from '$lib/components/MemberDialogs.svelte';
  import { ApiError, get } from '$lib/api/client';
  import type { AppChange, Items, Page, Store } from '$lib/api/shapes';
  import { ACCESS_RECHECK_MS, keysQuery, membersQuery, storesQuery } from '$lib/queries';
  import { queryClient } from '$lib/query';
  import { store } from '$lib/store.svelte';
  import { session } from '$lib/session.svelte';
  import { dayMonthTime, longDate } from '$lib/format';
  import { SHARING_UNAVAILABLE, ROLE_LABEL, appChange, canManageApp, memberName } from '$lib/sharing';
  import { isStoreId } from '$lib/snapshots';

  const id = $derived(page.params.id ?? '');
  const usersPage = $derived(page.url.searchParams.get('user'));
  const enabled = $derived(!!session.server && session.signInOn);
  const operator = $derived(!!usersPage && isStoreId(usersPage) && session.isAdmin && enabled);
  let action = $state<MemberAction | null>(null);
  let actionFor = $state<{ id: string; operator: boolean } | null>(null);
  const stores = storesQuery(() => !!action && !operator);
  const adminStores = createQuery(() => ({
    queryKey: ['user-stores', usersPage],
    queryFn: () => get<Items<Store>>(`/v1/users/${usersPage}/stores`).then((r) => r.items),
    enabled: operator,
    refetchInterval: action && operator ? ACCESS_RECHECK_MS : false,
  }));
  const mine = $derived(stores.data?.find((s) => s.id === id));
  const app = $derived((operator ? adminStores.data : stores.data)?.find((s) => s.id === id && s.kind === 'app' && s.shared));
  const members = membersQuery(() => (enabled && app ? id : null), () => operator);
  const people = $derived(members.data ?? []);
  const me = $derived(people.find((p) => p.userId === session.value?.user?.id));
  const active = $derived(app?.status === 'active');
  const manager = $derived(!operator && canManageApp(app?.role));
  const history = $derived(!!app && (manager || operator));
  const changes = createInfiniteQuery(() => ({
    queryKey: ['app-changes', id, operator],
    queryFn: ({ pageParam }) => get<Page<AppChange>>(`/v1/${operator ? 'admin/' : ''}stores/${id}/changes`, { query: { cursor: pageParam } }),
    initialPageParam: null as string | null,
    getNextPageParam: (last: Page<AppChange>) => last.nextCursor,
    enabled: history,
  }));
  const keys = keysQuery(() => (active && mine && (manager || operator) ? id : null));
  const back = $derived(operator ? '/users' : `/apps/${id}`);

  function mayAct(next: MemberAction) {
    if (!enabled || !app) return false;
    if (operator && adminStores.error instanceof ApiError && adminStores.error.code === 'permission_denied') return false;
    if (next.kind === 'owner') {
      return operator ? active || !!app.recoverableByAdmin : active && app.role === 'owner';
    }
    if (!active) return false;
    if (next.kind === 'add') return manager;
    if (next.member.userId === app.owner.id) return false;
    if (next.kind === 'role') return manager;
    if (next.kind === 'leave') return !operator && next.member.userId === me?.userId;
    return (manager || operator) && next.member.userId !== me?.userId;
  }

  function show(next: MemberAction) {
    if (!mayAct(next)) return;
    actionFor = { id, operator };
    action = next;
  }

  function refresh(kind: MemberAction['kind']) {
    if (kind === 'leave') {
      if (store.id === id) store.gone();
      void goto('/apps');
    } else if (kind === 'owner' && operator) {
      void goto('/users');
    }
    void queryClient.invalidateQueries({ queryKey: ['stores'] });
    void queryClient.invalidateQueries({ queryKey: ['store-detail', id] });
    void queryClient.invalidateQueries({ queryKey: ['members', id] });
    void queryClient.invalidateQueries({ queryKey: ['keys', id] });
    void queryClient.invalidateQueries({ queryKey: ['app-changes', id] });
    if (operator) {
      void queryClient.invalidateQueries({ queryKey: ['user-stores'] });
      void queryClient.invalidateQueries({ queryKey: ['users'] });
    }
  }
</script>

<Screen title="Members">
  <PageHeader title="Members" meta={app?.name} crumb={{ href: back, label: operator ? 'Users' : (app?.name ?? 'App') }} />
  {#if !enabled}
    <p class="lede">{SHARING_UNAVAILABLE}</p>
  {:else if (operator ? adminStores : stores).isPending}
    <Loading />
  {:else if (operator ? adminStores : stores).isError}
    {@const list = operator ? adminStores : stores}
    <LoadFailed error={list.error} onretry={() => list.refetch()} />
  {:else if !app}
    <div class="empty"><p>No shared app with this ID.</p><a class="btn-secondary" href={operator ? '/users' : '/apps'}>Back</a></div>
  {:else}
    <div class="toolbar">
      {#if operator}<span class="tag">Server admin</span>{/if}
      {#if active && manager}
        <button type="button" class="btn-primary" onclick={() => show({ kind: 'add' })}>Add people</button>
      {/if}
      {#if active && !operator && me && me.role !== 'owner'}
        <button type="button" class="btn-secondary" onclick={() => show({ kind: 'leave', member: me })}>Leave</button>
      {/if}
    </div>
    {#if members.isPending}
      <Loading />
    {:else if members.isError}
      <LoadFailed error={members.error} onretry={() => members.refetch()} />
    {:else}
      <div class="card table-card">
        <div class="table-scroll">
          <div class="table people-table" role="table" aria-label="People in {app.name}">
            <div class="thead" role="row">
              <span role="columnheader">Name</span><span role="columnheader">Email</span><span role="columnheader">Role</span>
              <span role="columnheader">Joined</span><span role="columnheader">Added by</span>
              <span role="columnheader"><span class="visually-hidden">Actions</span></span>
            </div>
            {#each people as person (person.userId)}
              {@const by = people.find((p) => p.userId === person.addedBy)}
              {@const self = person.userId === session.value?.user?.id}
              <div class="trow" class:dim={person.status === 'deleted'} role="row">
                <span role="cell" class="cell-main"><strong>{memberName(person)}</strong>{#if self}<span class="sub">You</span>{/if}{#if person.status === 'deleted'}<span class="sub">Account removed</span>{/if}</span>
                <span role="cell" class="val">{person.email ?? '—'}</span>
                <span role="cell"><span class="tag">{ROLE_LABEL[person.role]}</span></span>
                <span role="cell" class="val">{longDate(person.joinedAt)}</span>
                <span role="cell" class="val">{by ? memberName(by) : person.addedBy ? 'Former member' : '—'}</span>
                <span role="cell" class="row-actions">
                  {#if person.role === 'owner'}
                    {#if operator && (active || app.recoverableByAdmin)}
                      <button type="button" class="btn-secondary btn-small" onclick={() => show({ kind: 'owner' })}>Name an owner</button>
                    {:else if active && app.role === 'owner' && !operator}
                      <button type="button" class="btn-secondary btn-small" onclick={() => show({ kind: 'owner' })}>Hand over ownership</button>
                    {/if}
                  {:else if active && (manager || operator)}
                    {#if manager}
                      <button type="button" class="btn-secondary btn-small" aria-label="Change role for {memberName(person)}" onclick={() => show({ kind: 'role', member: person })}>Change role</button>
                    {/if}
                    {#if !self}<button type="button" class="btn-secondary btn-small" aria-label="Remove {memberName(person)}" disabled={manager && !keys.data} onclick={() => show({ kind: 'remove', member: person })}>Remove</button>{/if}
                  {/if}
                </span>
              </div>
            {/each}
          </div>
        </div>
      </div>
      {#if manager && keys.isError}<LoadFailed error={keys.error} onretry={() => keys.refetch()} />{/if}
    {/if}

    {#if history}
      <section class="card" aria-labelledby="app-changes">
        <div class="card-head"><h2 class="card-title" id="app-changes">Changes to this app</h2></div>
        {#if changes.isPending}
          <Loading />
        {:else if changes.isError && !changes.data}
          <LoadFailed error={changes.error} onretry={() => changes.refetch()} />
        {:else}
          {#each changes.data?.pages.flatMap((p) => p.items) ?? [] as change (change.id)}
            {@const entry = appChange(change, people, keys.data ?? [])}
            <div class="fade-row change">
              <span class="change-label"><strong>{entry.action}</strong><span class="caption">{entry.actor}{entry.context ? ` · ${entry.context}` : ''}</span></span>
              <time class="caption" datetime={change.at}>{dayMonthTime(change.at)}</time>
            </div>
          {:else}
            <p class="muted">No changes yet.</p>
          {/each}
          {#if changes.isFetchNextPageError}<p class="field-error" role="alert">Could not load more changes.</p>{/if}
          {#if changes.hasNextPage}
            <button type="button" class="btn-secondary btn-small" disabled={changes.isFetchingNextPage} onclick={() => changes.fetchNextPage()}>Load more changes</button>
          {/if}
        {/if}
      </section>
    {/if}
  {/if}
</Screen>

<MemberDialogs storeId={id} appName={app?.name ?? ''} {people} keys={keys.data} {operator} bind:action
  allowed={(next) => actionFor?.id === id && actionFor.operator === operator && mayAct(next)} ondone={refresh} />

<style>
  .people-table { grid-template-columns: minmax(14ch, 1fr) minmax(22ch, 1fr) auto auto minmax(12ch, 1fr) auto; }
  .people-table .val { overflow: hidden; text-overflow: ellipsis; }
  .change { justify-content: space-between; flex-wrap: wrap; }
  .change-label { display: grid; overflow-wrap: anywhere; }
</style>
