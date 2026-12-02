<!-- SPDX-License-Identifier: AGPL-3.0-only -->
<script module lang="ts">
  import type { Member } from '$lib/api/shapes';

  export type MemberAction =
    | { kind: 'add' }
    | { kind: 'role' | 'remove' | 'leave'; member: Member }
    | { kind: 'owner' };
</script>

<script lang="ts">
  import Dialog from './Dialog.svelte';
  import { ApiError, del, patch, post } from '$lib/api/client';
  import type { AddMember, ApiKey, ChangeMember, HandOver, StoreRole } from '$lib/api/shapes';
  import { ADD_PEOPLE, LEAVE_APP, MEMBER_ROLES, REMOVE_MEMBER, REVOKE_MEMBER_KEYS, ROLE_LABEL, handOverTo, keysMadeBy, memberName } from '$lib/sharing';
  import { liveKey } from '$lib/queries';

  let {
    storeId, appName, people = [], keys, operator = false, action = $bindable(null), allowed, ondone,
  }: {
    storeId: string;
    appName: string;
    people?: Member[];
    keys?: ApiKey[];
    operator?: boolean;
    action?: MemberAction | null;
    allowed: (action: MemberAction) => boolean;
    ondone: (kind: MemberAction['kind']) => void;
  } = $props();

  const base = $derived(`/v1/${operator ? 'admin/' : ''}stores/${storeId}`);
  const member = $derived(action && 'member' in action ? action.member : null);
  const name = $derived(member ? memberName(member) : '');
  const made = $derived(member && keys ? keysMadeBy(keys, member.userId).filter((key) => liveKey(key)) : []);
  const successors = $derived(people.filter((p) => p.status === 'active' && (operator ? p.role !== 'owner' : p.role === 'admin')));
  let email = $state('');
  let role = $state<StoreRole>('editor');
  let revoke = $state(true);
  let nextOwner = $state('');
  let confirm = $state('');
  let busy = $state(false);
  let error = $state('');
  const permitted = $derived(action !== null && allowed(action));
  $effect(() => {
    if (action && !permitted) action = null;
  });
  $effect(() => {
    void action;
    email = '';
    role = member?.role ?? 'editor';
    revoke = true;
    nextOwner = '';
    confirm = '';
    error = '';
  });

  const title = $derived.by(() => {
    switch (action?.kind) {
      case 'add': return 'Add people';
      case 'role': return `Change role for ${name}`;
      case 'remove': return `Remove ${name} from ${appName}?`;
      case 'leave': return `Leave ${appName}?`;
      case 'owner': return operator ? 'Name an owner' : 'Hand over ownership';
      default: return '';
    }
  });
  const selected = $derived(successors.find((p) => p.userId === nextOwner));
  const ready = $derived(action?.kind === 'add' ? email.trim().length > 0
    : action?.kind === 'role' ? !!member && role !== member.role
    : action?.kind === 'owner' ? !!selected && confirm === appName
    : !!action);
  const submitLabel = $derived(action?.kind === 'add' ? 'Add person' : action?.kind === 'role' ? 'Save role'
    : action?.kind === 'owner' ? (operator ? 'Name owner' : 'Hand over') : action?.kind === 'remove' ? 'Remove person' : 'Leave app');

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    if (!action || !permitted || busy || !ready) return;
    const current = action;
    busy = true;
    error = '';
    try {
      switch (current.kind) {
        case 'add':
          await post(`${base}/members`, { email: email.trim(), role } satisfies AddMember);
          break;
        case 'role':
          await patch(`${base}/members/${current.member.userId}`, { role } satisfies ChangeMember);
          break;
        case 'remove':
          await del(`${base}/members/${current.member.userId}`, { query: { revokeKeys: revoke } });
          break;
        case 'leave':
          await del(`${base}/members/${current.member.userId}`);
          break;
        case 'owner':
          await post(`${base}/owner`, { userId: nextOwner } satisfies HandOver);
          break;
      }
      action = null;
      ondone(current.kind);
    } catch (e) {
      error = e instanceof ApiError ? e.message : 'Could not save this change.';
    } finally {
      busy = false;
    }
  }

  const form = $props.id();
</script>

<Dialog bind:open={() => permitted, (open) => { if (!open) action = null; }} {title} alert={action?.kind === 'remove' || action?.kind === 'leave'}>
  <form id={form} class="stack" onsubmit={submit}>
    {#if action?.kind === 'add'}
      <p class="dialog-text">{ADD_PEOPLE}</p>
      <label class="field">
        <span class="label">Email</span>
        <input class="input" type="email" autocomplete="email" required bind:value={email} />
      </label>
    {/if}
    {#if action?.kind === 'add' || action?.kind === 'role'}
      <label class="field">
        <span class="label">Role</span>
        <select class="select tall" bind:value={role}>
          {#each MEMBER_ROLES as r (r)}<option value={r}>{ROLE_LABEL[r]}</option>{/each}
        </select>
      </label>
    {:else if action?.kind === 'remove'}
      <p class="dialog-text">{REMOVE_MEMBER}</p>
      {#if made.length}
        <ul class="key-list">{#each made as key (key.id)}<li>{key.name}</li>{/each}</ul>
      {:else if keys}
        <p class="dialog-text">They have no active keys for this app.</p>
      {/if}
      {#if made.length || !keys}
        <label class="check">
          <input type="checkbox" bind:checked={revoke} />
          <span class="t"><span>{operator && !keys ? 'Revoke this person’s active keys too' : 'Revoke these keys too'}</span><span class="hint">{REVOKE_MEMBER_KEYS}</span></span>
        </label>
      {/if}
    {:else if action?.kind === 'leave'}
      <p class="dialog-text">{LEAVE_APP}</p>
    {:else if action?.kind === 'owner'}
      {#if !successors.length}
        <p class="dialog-text">{operator ? 'An active member must be in the app to become its owner.' : 'Make someone an app admin first.'}</p>
      {:else}
        <label class="field">
          <span class="label">{operator ? 'New owner' : 'App admin'}</span>
          <select class="select tall" bind:value={nextOwner} required>
            <option value="">Choose a person</option>
            {#each successors as person (person.userId)}
              <option value={person.userId}>{memberName(person)}</option>
            {/each}
          </select>
        </label>
        {#if selected}
          <p class="dialog-text">{handOverTo(memberName(selected), operator)}</p>
        {/if}
        <label class="field">
          <span class="label">Type the app’s name to confirm</span>
          <input class="input" autocomplete="off" bind:value={confirm} />
        </label>
      {/if}
    {/if}
    {#if error}<span class="field-error" role="alert">{error}</span>{/if}
  </form>
  {#snippet actions()}
    <button type="button" class="btn-secondary" disabled={busy} onclick={() => (action = null)}>Cancel</button>
    <button type="submit" form={form} class:btn-danger={action?.kind === 'remove' || action?.kind === 'leave'} class:btn-primary={action?.kind !== 'remove' && action?.kind !== 'leave'} disabled={!ready || busy}>{submitLabel}</button>
  {/snippet}
</Dialog>

<style>
  .key-list { margin: 0; padding-inline-start: var(--space-5); overflow-wrap: anywhere; }
</style>
