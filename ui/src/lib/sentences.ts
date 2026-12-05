// SPDX-License-Identifier: AGPL-3.0-only
// The UI's fixed sentences.

const GUIDE = 'See the recovery guide.';

const LOCK: Record<string, { server?: string; local?: string }> = {
  master_key_missing: {
    server: 'Knoggin cannot find the key that protects this store. Whoever runs this server must put the key back.',
    local: 'Knoggin cannot find the key that protects your memories. Put the key back, and Knoggin unlocks by itself within a minute.',
  },
  snapshot_unreadable: {
    server: 'The saved copies of this store could not be read. Nothing was overwritten. Whoever runs this server can bring back an earlier restore point.',
    local: 'The saved copies of this store could not be read. Nothing was overwritten. See the recovery guide.',
  },
  format_too_new: {
    server: 'This store was saved by a newer version of Knoggin. Whoever runs this server can upgrade it.',
    local: 'This store was saved by a newer version of Knoggin. Upgrade Knoggin to open it.',
  },
  out_of_memory: {
    server: 'This store is larger than the memory it is allowed. Whoever runs this server can raise the limit.',
  },
  state_unreadable: {
    local: 'Knoggin’s own records could not be read. Stop Knoggin, then run knoggin state use-previous.',
  },
  state_missing: {
    local: 'Knoggin’s own records are missing, but your stores are still here. See the recovery guide.',
  },
  state_rolled_back: {
    local: 'Knoggin’s own records are older than the newest copy this computer has seen, or it has lost track of the newest. If you restored a backup on purpose, stop Knoggin, then run knoggin state accept-restore.',
  },
};

/** The one sentence for a locked store or install. When it ends with the recovery
 *  guide, `text` stops before "recovery guide." so the caller can make it a link. */
export function lockSentence(reason: string, server: boolean): { text: string; guide: boolean } {
  const r = LOCK[reason] ?? LOCK.master_key_missing;
  const t = (server ? (r.server ?? r.local) : (r.local ?? r.server)) as string;
  return t.endsWith(GUIDE) ? { text: t.slice(0, -'recovery guide.'.length), guide: true } : { text: t, guide: false };
}

/** One short cause for "The model is not available.", with a trailing space. */
export function modelCause(reason: string | null): string {
  switch (reason) {
    case 'offline':
      return 'No connection. ';
    case 'files_missing':
    case 'hash_mismatch':
      return 'The model files are missing or damaged. ';
    case 'disk_full':
      return 'The disk is full. ';
    case 'load_failed':
      return 'The model could not be loaded. ';
    default:
      return '';
  }
}

/** `rate_limited` for `containers_per_user`: the owner of the store's apps has too many of
 *  their isolated and shared apps open. `owner` is whether that is the person reading. */
export function containersPerUser(owner: boolean): string {
  return owner
    ? 'Too many of your isolated and shared apps are open at once. Try again in a few minutes.'
    : 'This app cannot start right now because its owner has too many apps running. Try again in a few minutes.';
}

/** `unavailable` for `not_saved`: the memory is forgotten, but no snapshot without it is
 *  saved yet. Forgetting it again waits for that save. */
export const NOT_SAVED = 'Forgotten, but not saved yet. Knoggin keeps trying; forget it again to wait for the save.';

/** What the Forget dialog says forgetting does. */
export function forgetEffect(server: boolean): string {
  return server
    ? 'This memory is removed from the store now. Older snapshots keep it for a day, in which whoever runs this server can bring it back; then they are removed.'
    : 'This memory is removed from the store now. Older snapshot files keep it for a day; then they are removed.';
}

/** A storage size as the server writes it: MiB below 1 GiB, else GiB, one decimal. */
function storageSize(bytes: number): string {
  const mib = bytes / (1024 * 1024);
  return mib < 1024 ? `${mib.toFixed(1)} MiB` : `${(mib / 1024).toFixed(1)} GiB`;
}

/** An account's storage: "x of y used". */
export function usedOf(quota: { usedBytes: number; limitBytes: number }): string {
  return `${storageSize(quota.usedBytes)} of ${storageSize(quota.limitBytes)} used`;
}

/** The setting of an app that runs it in a container of its own, on a server. */
export const ISOLATED = {
  label: 'Run in its own container',
  help: 'Keeps this app’s memories out of reach of your other agents even if one is broken into. Uses more of the server.',
  tag: 'isolated',
};

/** A failed sign-in (`/signin?error=<code>`). "server" becomes "install" on a local install. */
export function signInError(code: string, server: boolean): string {
  const where = server ? 'server' : 'install';
  switch (code) {
    case 'provider_error':
      return 'The sign-in service did not answer. Try again in a moment.';
    case 'not_allowed':
      return `This account is not allowed to use this Knoggin ${where}. Ask whoever runs it.`;
    case 'account_removed':
      return `This account was removed from this Knoggin ${where}.`;
    case 'email_unverified':
      return 'Verify your email address with your sign-in provider, then try again.';
    default:
      return 'This sign-in link has expired. Start again.';
  }
}

/** The pages that are not for this person. */
export const NOT_FOR_YOU = {
  member: 'This page is for admins of this server.',
  usersLocal: 'The local install has one user, so it has no Users page.',
  usersSignInOff: 'With sign-in off there is one user, so there is no Users page.',
  statusLocal: 'Server status belongs to a Knoggin server. The local install shows its system details under Health and in Settings.',
};

export const KEYS_ELSEWHERE = 'Keys are managed on the machine that runs Knoggin. Run knoggin open there.';

/** Deleting your own account on a server: the apps you share go on without you. */
export const LEAVE_SHARED_APPS = 'You will leave the apps you share. They keep working for everyone else. You will not be put back if you undo.';

/** Why a restore failed (`Restore.reason`), as the clause in the failed-restore banner. The
 *  record keeps six reasons and `unknown` for any other. */
const RESTORE_REASON: Record<string, string> = {
  snapshot_unreadable: 'it could not be read',
  snapshot_missing: 'it no longer exists',
  out_of_memory: 'it is too large for this server',
  format_too_new: 'it was made by a newer version',
  key_unavailable: 'its key could not be opened',
  forgot_meanwhile: 'a memory was forgotten after you asked, and restoring would bring it back',
  unknown: 'the cause is not known',
};

/** The failed-restore banner. The store is unchanged either way. */
export function restoreFailed(reason: string | null): string {
  return `That snapshot could not be used (${RESTORE_REASON[reason ?? ''] ?? RESTORE_REASON.unknown}). The store is unchanged.`;
}

/** Why the clean-up after a forget is delayed (`forgetCleanup.reason`). */
export function cleanupDelayed(reason: string | null): string {
  const delayed = 'Clean-up after a forget is delayed.';
  if (reason === 'waiting_for_store') {
    return `${delayed} The store is closed. The undo window starts when the full copy is saved. Older snapshots become eligible for removal when the window ends.`;
  }
  const why: Record<string, string> = {
    upload_budget: 'This server has used its upload allowance for this hour.',
    storage_unavailable: 'Snapshot storage cannot be reached.',
    store_locked: 'This store cannot be opened.',
  };
  return `${delayed} ${why[reason ?? ''] ?? 'Knoggin keeps trying.'} Older snapshots still hold the forgotten memory until it finishes.`;
}

/** A sentence whose odd parts are names, shown in italics. Joined, it is the plain text. */
export type Named = string[];

/** The Snapshots screen. Times and dates come formatted. */
export const SNAPSHOTS = {
  intro: (days: string) =>
    `Knoggin saves a snapshot of this store a few seconds after every change. Snapshots stay for ${days} and thin out as they age. Keep one to hold on to it.`,
  empty: 'No snapshots yet.',
  lookOnly: 'Only the owner or an app admin can keep or restore snapshots.',
  restoring: (name: string, time: string): Named => ['Restoring to ', name, ` (${time})… Writes wait until it is done.`],
  /** Without `before`, the snapshot that holds what was saved after that point is gone. */
  restored: (name: string, time: string, who: string, before?: { name: string; until: string }): Named =>
    before
      ? ['Restored to ', name, ` (${time}) by ${who}. What was saved after that point is in the snapshot `, before.name, ` until ${before.until}.`]
      : ['Restored to ', name, ` (${time}) by ${who}.`],
  expired: (name: string): Named => ['The restore to ', name, ' was dropped because that snapshot was removed first. The store is unchanged.'],
  forgetWaiting: (at: string | null, removes: string | null) =>
    `A memory was forgotten ${at ? `on ${at}` : 'recently'}. ${removes
      ? `Snapshots from before then are removed on ${removes}, kept ones too. Restoring one before then brings the forgotten memory back.`
      : 'After a new snapshot is saved, older snapshots stay for the undo window, kept ones too. Restoring an older snapshot brings the forgotten memory back.'}`,
  manualLimit: (max: number, date: string) => `This store already has ${max} manual snapshots. Delete one, or wait until ${date} when the oldest expires.`,
  unchanged: (name: string): Named => ['Nothing has changed since ', name, '. No new snapshot was made.'],
  stopKeeping: (time: string) => `Nothing else holds this snapshot. It will be removed on ${time}. You can keep it again until then.`,
  deleteTitle: (name: string) => `Delete ${name}?`,
  deleteBody: (time: string) => `It is removed on ${time}. You can undo this until then. Later snapshots that build on it keep working.`,
  restoreTitle: (store: string, name: string, time: string) => `Restore ${store} to ${name} (${time})?`,
  restorePoints: (until: string) => [
    'The store goes back to how it was then. Changes made after that point are undone.',
    `Knoggin first saves the store as it is now and holds that snapshot until ${until}. Undo restore brings it back.`,
    'Agents using this store wait a few seconds while it restores.',
    'Keys, people and the app’s name do not change.',
  ],
  /** The extra line of the delete-app dialog when the app has kept snapshots. */
  keptGoToo: (n: number, days: number) =>
    `This also removes ${n} kept ${plural(n, 'snapshot', 'snapshots')} when ${days === 1 ? 'the day is' : `the ${days} days are`} over.`,
  bringsBack: (at: string | null) =>
    at ? `This brings back memories that were forgotten on ${at}.` : 'This brings back memories that were forgotten since.',
};

/** A refused snapshot action (`error.reason`), or `null` for a reason without its own sentence. */
export function snapshotRefusal(reason: string | null): string | null {
  switch (reason) {
    case 'restore_in_progress':
      return 'A restore of this store is not finished yet.';
    case 'below_floor':
      return 'This snapshot is older than a forget made more than a day ago and is being removed.';
    case 'would_undo_forget':
      return 'This snapshot is from before a forget. Restoring it brings the forgotten memories back.';
    case 'snapshot_gone':
      return 'That snapshot was just removed.';
    case 'snapshot_limit':
      return 'This store holds as many of these snapshots as it may. Delete one, or stop keeping one, first.';
    default:
      return null;
  }
}

export const plural = (n: number, one: string, many: string) => (n === 1 ? one : many);
