# Knoggin plugin: privacy

The plugin connects your agent to a Knoggin that you run: the local install on your own machine, or a server you or your organization deploy. Memories go only there. The plugin sends nothing to the Knoggin project or to anyone else, and it collects no usage data.

Recall through the plugin is read-only: it changes nothing, not even the record of when a memory was last read. The plugin saves a memory when you ask it to, or when the agent decides something is worth keeping, and it tells you what it saved.

## When a forgotten memory can come back

1. **Forgetting erases a memory from the live store at once,** and the forget answers only once a snapshot without it is saved, so a crash cannot bring it back.
2. **For a day, older snapshots still hold it.** On a server, whoever runs it can bring it back by restoring one of them in that day; on a local install the older snapshot files stay in your data folder for that day. An agent's key or sign-in token can never bring it back. The older snapshots are then removed, 24 to 26 hours after the forget.
3. **Bucket backups can keep it longer.** A server whose bucket keeps deleted snapshots for some days (on AWS, `undelete_days`), or whose bucket is itself backed up, holds the memory, encrypted, for that much longer.

Whoever runs the Knoggin server can read every memory on it. On a local install that is you.
