<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<!-- Server status (admins on a server). Read-only. -->
<script lang="ts">
  import { createQuery } from '@tanstack/svelte-query';
  import Screen from '$lib/components/Screen.svelte';
  import PageHeader from '$lib/components/PageHeader.svelte';
  import NotForYou from '$lib/components/NotForYou.svelte';
  import LoadFailed from '$lib/components/LoadFailed.svelte';
  import Loading from '$lib/components/Loading.svelte';
  import { session } from '$lib/session.svelte';
  import { NOT_FOR_YOU } from '$lib/sentences';
  import { get } from '$lib/api/client';
  import type { AdminStatus } from '$lib/api/shapes';
  import { count } from '$lib/format';

  const denied = $derived(session.local ? NOT_FOR_YOU.statusLocal : !session.isAdmin ? NOT_FOR_YOU.member : null);
  const status = createQuery(() => ({ queryKey: ['admin-status'], queryFn: () => get<AdminStatus>('/v1/admin/status'), enabled: !denied }));
  const s = $derived(status.data);
  const BACKENDS: Record<string, string> = {
    dynamodb: 'DynamoDB',
    postgres: 'Postgres',
    local_file: 'Local file',
    kms: 'AWS KMS · one data key per store',
    keychain: 'System keychain',
    key_file: 'Key file',
  };
  const storage = $derived(
    s ? (s.backends.objectStorage === 's3' && s.storage ? `S3 · ${s.storage.bucket} · ${s.storage.region}` : s.backends.objectStorage === 'local_dir' ? 'Local folder' : s.backends.objectStorage) : '',
  );
  const digest = (d: string | null) => (d ? `${d.slice(0, 15)}…` : 'no image digest');
</script>

<Screen title="Server status">
  {#if denied}
    <NotForYou title="Server status" sentence={denied} />
  {:else}
    <PageHeader title="Server status" meta="read-only" />
    {#if status.isPending}
      <Loading />
    {:else if status.isError || !s}
      <LoadFailed error={status.error} onretry={() => status.refetch()} />
    {:else}
      <section class="card" aria-label="Now">
        <div class="tiles">
          <div class="tile"><span class="tl">Build</span><span class="tv">{s.version}</span><span class="tc mono">{digest(s.imageDigest)}</span></div>
          <div class="tile"><span class="tl">Active containers</span><span class="tv">{count(s.containers?.claimed ?? 0)}</span><span class="tc">of {count(s.users.total)} users</span></div>
          <div class="tile"><span class="tl">Warm pool</span><span class="tv">{count(s.containers?.ready ?? 0)}</span><span class="tc">blank, ready to claim</span></div>
          <div class="tile">
            <span class="tl">Sign-in</span><span class="tv">{session.signInOn ? 'On' : 'Off'}</span>
            <span class="tc">{session.signInOn ? `OAuth · ${session.value?.provider?.name ?? ''}` : 'anyone who can reach it'}</span>
          </div>
        </div>
      </section>
      <div class="row top">
        <section class="card narrow" aria-label="Backends">
          <div class="card-head"><h2 class="card-title">Backends</h2></div>
          <dl class="kv">
            <dt>Storage</dt><dd>{storage}</dd>
            <dt>State database</dt><dd>{BACKENDS[s.backends.stateDb] ?? s.backends.stateDb}</dd>
            <dt>Key service</dt><dd>{BACKENDS[s.backends.keyProvider] ?? s.backends.keyProvider}</dd>
          </dl>
        </section>
      </div>
      <p class="caption"><a href="/snapshots">Snapshots have their own screen</a>.</p>
      {#if s.forgetCleanupOverdue > 0}
        <p class="caption"><a href="/snapshots?scope=server">{count(s.forgetCleanupOverdue)} {s.forgetCleanupOverdue === 1 ? 'store has' : 'stores have'} a delayed forget clean-up</a>.</p>
      {/if}
    {/if}
  {/if}
</Screen>

<style>
  .top {
    align-items: flex-start;
  }
</style>
