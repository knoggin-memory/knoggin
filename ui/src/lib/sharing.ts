// SPDX-License-Identifier: AGPL-3.0-only
import type { ApiKey, AppChange, Member, Store, StoreRole } from './api/shapes';

export const ROLE_LABEL: Record<StoreRole, string> = {
  owner: 'Owner',
  admin: 'App admin',
  editor: 'Editor',
  viewer: 'Viewer',
};
export const MEMBER_ROLES = ['viewer', 'editor', 'admin'] as const;
export const canManageApp = (role?: StoreRole) => role === 'owner' || role === 'admin';
export const canWriteMemories = (role?: StoreRole) => canManageApp(role) || role === 'editor';
export const memberName = (member: Member) => member.name || member.email || 'Unnamed person';
export const keysMadeBy = (keys: ApiKey[], userId: string) => keys.filter((key) => key.createdBy.id === userId);

export const SHARING_UNAVAILABLE = 'Sharing needs a server with sign-in. Here, give each agent a key.';
export const ADD_PEOPLE = 'They must have signed in to this server at least once. They are added at once; no email is sent.';
export const KEYS_STOPPED = "This app's keys are stopped because its owner can no longer sign in. Ask a server admin to remove them.";
export const ROTATE_MAKER_LEFT = "Made by someone who can no longer manage this app's keys. Rotate it.";
export const SNAPSHOT_KEY_HELP = 'It can never bring back forgotten memories.';
export const REMOVE_MEMBER = 'They lose access at once.';
export const LEAVE_APP = 'You lose access at once. An app admin can add you again.';
export const REVOKE_MEMBER_KEYS = 'Agents that use these keys stop working.';
export const handOverTo = (name: string, operator: boolean) =>
  `${name} becomes the owner at once.${operator ? '' : ' You stay as an app admin.'}`;
export const undoUserRemoval = (name: string) =>
  `Undo brings back ${name}'s own stores. It does not put them back into shared apps; an app admin adds them again.`;
export const lostAppAccess = (name: string) => `You no longer have access to ${name}.`;
export const sharedAppDeletion = (app: Pick<Store, 'deletedWithOwner' | 'owner'>, date: string) =>
  app.deletedWithOwner
    ? `Deleted with the owner’s account, erased on ${date}`
    : `Deleted by ${app.owner.name ?? 'the owner'}, erased on ${date}`;
export const restoreForEveryone = (people: number) =>
  `This changes the app for everyone in it (${people} ${people === 1 ? 'person' : 'people'}).`;
export const shareApp = (storage: string | null) =>
  `Sharing lets other people on this server use this app. This app will run separately from your other apps${storage ? ` and gets its own ${storage} of storage` : ''}. Everyone you add can read everything in it; editors and app admins can also change it. Existing keys keep working.`;

export function savedByLabel(savedBy: string, members: Member[], keys: ApiKey[]): string {
  const [kind, id] = savedBy.split(':', 2);
  if (kind === 'api_key') {
    const key = keys.find((k) => k.id === id);
    return key ? `key ${key.name}` : 'an API key';
  }
  if (kind === 'session' || kind === 'oauth') {
    const person = members.find((m) => m.userId === id);
    return person ? memberName(person) : 'a person';
  }
  return kind === 'import' ? 'an import' : 'Knoggin';
}

const ACTION: Record<string, string> = {
  sharing_on: 'Turned on sharing',
  sharing_off: 'Turned off sharing',
  member_added: 'Added a member',
  member_role_changed: 'Changed a member’s role',
  member_removed: 'Removed a member',
  member_left: 'Left the app',
  owner_changed: 'Changed the owner',
  key_created: 'Created a key',
  key_rotated: 'Rotated a key',
  key_revoked: 'Revoked a key',
  app_renamed: 'Renamed the app',
  app_deleted: 'Deleted the app',
  app_undeleted: 'Undid app deletion',
  snapshot_kept: 'Kept a snapshot',
  snapshot_released: 'Stopped keeping a snapshot',
  snapshot_deleted: 'Deleted a snapshot',
  snapshot_undeleted: 'Undid snapshot deletion',
  restore_started: 'Started a restore',
  restore_undone: 'Undid a restore',
  restore_cancelled: 'Cancelled a restore',
  forget_undone: 'Brought back forgotten memories',
};

export function appChange(change: AppChange, members: Member[], keys: ApiKey[]) {
  const person = (id: string) => {
    const member = members.find((m) => m.userId === id);
    return member ? memberName(member) : 'Former member';
  };
  const actor = change.asServerAdmin ? 'Server admin' : change.actor ? person(change.actor)
    : change.actorKey ? savedByLabel(`api_key:${change.actorKey}`, members, keys) : 'Knoggin';
  const detail = change.detail;
  const fields = detail && typeof detail === 'object' && !Array.isArray(detail) ? detail : {};
  const role = (value: unknown) => MEMBER_ROLES.find((r) => r === value);
  const from = role(fields.from);
  const to = role(fields.to ?? fields.role);
  const renamed = change.action === 'app_renamed' && typeof fields.from === 'string' && typeof fields.to === 'string'
    ? `${fields.from} → ${fields.to}`
    : null;
  const context = [
    change.subject && change.subject !== change.actor ? person(change.subject) : null,
    typeof fields.name === 'string' ? fields.name : null,
    to ? (from ? `${ROLE_LABEL[from]} → ${ROLE_LABEL[to]}` : ROLE_LABEL[to]) : null,
    renamed,
    typeof fields.revokedKeys === 'number' && fields.revokedKeys > 0 ? `${fields.revokedKeys} ${fields.revokedKeys === 1 ? 'key' : 'keys'} revoked` : null,
  ].filter(Boolean).join(' · ');
  return { action: ACTION[change.action] ?? 'Updated this app', actor, context };
}
