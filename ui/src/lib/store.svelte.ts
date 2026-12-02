// SPDX-License-Identifier: AGPL-3.0-only
// The current store: one global setting, shown in the sidebar switcher, kept in
// the browser and sent on every store request as `Knoggin-Store`.
import { observe, setStoreHeader } from './api/client';
import { queryClient } from './query';
import { session } from './session.svelte';
import { scope } from './scope.svelte';
import { selection } from './selection.svelte';
import type { Store } from './api/shapes';

const KEY = 'knoggin.store';
const NAME = 'knoggin.storeName';

function load(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

class CurrentStore {
  private chosen = $state<string | null>(load(KEY));
  lostApp = $state<string | null>(null);

  constructor() {
    observe((o) => {
      if (o.kind !== 'error' || !o.store || o.error.code !== 'store_deleting') return;
      this.gone();
    });
  }

  /** The store in use: the chosen one, else the personal store. */
  get id(): string | null {
    const id = this.chosen ?? session.value?.personalStoreId ?? null;
    setStoreHeader(id);
    return id;
  }

  get isPersonal() {
    return this.id === session.value?.personalStoreId;
  }

  set(id: string) {
    if (id === this.id) return;
    this.chosen = id === session.value?.personalStoreId ? null : id;
    this.lostApp = null;
    try {
      if (this.chosen) {
        localStorage.setItem(KEY, this.chosen);
        const name = queryClient.getQueryData<Store[]>(['stores'])?.find((s) => s.id === id)?.name;
        if (name) localStorage.setItem(NAME, name);
        else localStorage.removeItem(NAME);
      } else {
        localStorage.removeItem(KEY);
        localStorage.removeItem(NAME);
      }
    } catch {
      /* storage blocked: keep the choice for this page */
    }
    setStoreHeader(this.id);
    // Changing the store clears cached store data; its namespaces are its own.
    queryClient.removeQueries({ queryKey: ['store'] });
    scope.set(null);
    selection.select(null);
  }

  /** The current store answered `not_found` or `store_deleting`: fall back to the personal store.
   *  If the personal store itself is being deleted, the account was deleted somewhere else. */
  gone(accessLost = false) {
    if (this.isPersonal) void session.load();
    else {
      const name = queryClient.getQueryData<Store[]>(['stores'])?.find((s) => s.id === this.id)?.name ?? load(NAME);
      this.set(session.value?.personalStoreId ?? '');
      if (accessLost) this.lostApp = name ?? 'this app';
      void queryClient.invalidateQueries({ queryKey: ['stores'] });
    }
  }
}

export const store = new CurrentStore();
