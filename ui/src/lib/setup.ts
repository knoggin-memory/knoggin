// SPDX-License-Identifier: AGPL-3.0-only
// The steps of "Set up an agent". The commands and config for each agent are the ones in
// integrations/connectors, with this deployment's address.

export const TABS = [
  { id: 'claude-code', name: 'Claude Code' },
  { id: 'claude-ai', name: 'claude.ai' },
  { id: 'codex', name: 'Codex' },
  { id: 'cursor', name: 'Cursor' },
  { id: 'chatgpt', name: 'ChatGPT' },
  { id: 'plugin', name: 'Plugin' },
] as const;
export type Tab = (typeof TABS)[number]['id'];

export interface Step {
  text: string;
  code?: string;
  note?: string;
  /** A guide link after the text: "Sign-in guide", "sign-in guide" or "plugin guide". */
  link?: string;
  linkAfter?: string;
  /** "Open API keys" under the step. */
  keysLink?: boolean;
  /** The one sentence for a cookie session at a local install's public address. */
  keysElsewhere?: boolean;
}

export interface SetupInput {
  tab: Tab;
  /** The app's name, or null for the personal store. */
  app: string | null;
  /** The address form: a server, or a cookie session at a local install's public address. */
  addressForm: boolean;
  signInOn: boolean;
  /** Null on a local install without a TCP listener: agents there need no address. */
  publicUrl: string | null;
  mcpUrl: string | null;
  version: string;
  keysElsewhere: boolean;
}

// integrations/connectors/cursor/local.json (the same entry as claude-code/local.json).
const localEntry = '{\n  "mcpServers": {\n    "knoggin": {\n      "command": "knoggin",\n      "args": ["mcp"]\n    }\n  }\n}';
// integrations/connectors/cursor/server.json, with the address filled in.
const cursorServer = (url: string) => `{\n  "mcpServers": {\n    "knoggin": {\n      "url": "${url}"\n    }\n  }\n}`;

/** What the app page shows for connecting an agent: the SDK's variables, and the sentence
 *  about the address. Without an address only the key is needed, on this machine. */
export function appConnect(i: { server: boolean; remoteLocal: boolean; publicUrl: string | null; mcpUrl: string | null }): { env: string; text: string } {
  const lead = 'Agents reach this app with one of its keys. A key reaches this store and nothing else.';
  const addressed = (i.server || i.remoteLocal) && i.publicUrl !== null;
  return {
    env: addressed ? `KNOGGIN_BASE_URL=${i.publicUrl}\nKNOGGIN_API_KEY=<key>` : 'KNOGGIN_API_KEY=<key>',
    text: lead + (i.server ? '' : addressed && i.mcpUrl !== null ? ` MCP address: ${i.mcpUrl}` : ' On this machine no address is needed.'),
  };
}

export function setupSteps(i: SetupInput): Step[] {
  // Without an address (a local install whose TCP listener is off) only the local forms apply.
  const M = i.mcpUrl ?? '', B = i.publicUrl ?? '';
  const sv = i.addressForm && i.mcpUrl !== null && i.publicUrl !== null, on = i.signInOn;
  const out: Step[] = [];
  const s = (text: string, code?: string, note?: string) => out.push({ text, code, note });
  // claude.ai and ChatGPT connect from the internet and sign in with OAuth.
  const hosted = (who: string, steps: () => void) => {
    if (!on && sv) out.push({ text: `${who} connects only when sign-in is on. Whoever runs this server can turn it on. `, link: 'Sign-in guide', linkAfter: '' });
    else if (!on) out.push({ text: `${who} needs an address it can reach from the internet, with sign-in on. That is a Knoggin server, or this install behind a tunnel. See the `, link: 'sign-in guide', linkAfter: '.' });
    else steps();
  };

  if (i.app !== null) {
    if (i.keysElsewhere) out.push({ text: '', keysElsewhere: true });
    else out.push({ text: `Create an API key for ${i.app}. Leave Write off if the agent should only recall.`, keysLink: true });
    if (sv) {
      s('For the Python SDK, give the agent the API address and the key.', `KNOGGIN_BASE_URL=${B}\nKNOGGIN_API_KEY=<key>`, 'The SDK reads these two variables.');
      s('For an MCP client, use the MCP address.', M, 'The address is the same for every store. The key selects this app.');
      s('Send the key as a header.', 'Authorization: Bearer $KNOGGIN_API_KEY');
    } else {
      s('For the Python SDK, give the agent the key. On this machine no address is needed.', 'KNOGGIN_API_KEY=<key>', 'The SDK reads this variable.');
      s('For an MCP client, add the local bridge.', localEntry, 'Set KNOGGIN_API_KEY in the environment that starts the agent. On this machine no address is needed. The key selects this app.');
    }
    return out;
  }

  switch (i.tab) {
    case 'claude-code':
      if (!sv) s('Add Knoggin to Claude Code.', 'claude mcp add --scope user knoggin -- knoggin mcp', 'Claude Code starts Knoggin on this machine when it needs it.');
      else {
        s('Add the server to Claude Code.', `claude mcp add --scope user --transport http knoggin ${M}`);
        if (on) s('In Claude Code, run /mcp, choose knoggin and sign in.', undefined, 'Your browser opens to sign in.');
      }
      break;
    case 'claude-ai':
      hosted('claude.ai', () => {
        s('In Claude, open Customize, then Connectors, choose + Add and add a custom connector.');
        s('Name it Knoggin, paste the server address and choose Continue twice.', M);
        s('Choose Sign in now, then Add, and sign in when the browser asks.');
        // The user's own instruction to their assistant; Knoggin itself sends no such instruction.
        s('Optional. Add this line to your personal preferences in claude.ai:', 'At the start of each conversation, use Knoggin to load relevant context.');
      });
      break;
    case 'codex':
      if (!sv) s('Add Knoggin to Codex.', 'codex mcp add knoggin -- knoggin mcp');
      else {
        s('Add the server to Codex.', `codex mcp add knoggin --url ${M}`);
        if (on) s('Sign in.', 'codex mcp login knoggin');
      }
      break;
    case 'cursor':
      s('Add this to .cursor/mcp.json in a project, or to the global file.', sv ? cursorServer(M) : localEntry);
      if (sv && on) s('Open Cursor settings, then MCP, and sign in to knoggin.');
      break;
    case 'chatgpt':
      hosted('ChatGPT', () => {
        s('In ChatGPT on the web, open Plugins, choose the plus button, then Add custom MCP server.', undefined, 'Business and Enterprise/Edu plans. On Pro, a custom server may only read.');
        s('Give the server address, choose OAuth, and create it as a plugin.', M);
        s('Sign in when asked, then install the plugin.');
      });
      break;
    case 'plugin':
      out.push({
        text: 'Install the Knoggin plugin. The ',
        link: 'plugin guide',
        linkAfter: ' has the steps for Claude and for Codex.',
        note: 'It adds the connector and a memory skill. In Claude, the plugin adds /remember and /recall.',
      });
      if (sv) s('If the plugin asks for an address, give it this one:', `${M}/plugin`);
      else s('It connects through knoggin mcp --tool-set plugin. There is nothing to enter.');
      s(
        'Or let the installer set up the agents it finds on this machine.',
        sv ? `uvx knoggin@${i.version} init --server ${B}` : `uvx knoggin@${i.version} init`,
        'It shows each change and asks before making it.',
      );
      break;
  }
  return out;
}
