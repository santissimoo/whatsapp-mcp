import { accountRouter, defineApp, defineProvider, object, secrets, string } from "apps";
import { mcpHealth, mcpRouter } from "apps/mcp";

const url = "http://127.0.0.1:4320/whatsapp/mcp";
const headers = (token: string) => ({ Authorization: "Bearer " + token });

const provider = defineProvider({
  name: "WhatsApp Desktop",
  auth: {
    apiKey: secrets({ label: "Local bridge key", fields: object({ token: string({ minLength: 1 }) }) }),
  },
  health: (check) => mcpHealth(check, { url, headers: headers(check.account.fields.token) }),
});

export default defineApp(
  { user: { accounts: { service: provider.many() } } },
  async ({ user, signal }) => ({
    tools: await accountRouter(
      user?.accounts.service ?? [],
      (account) => mcpRouter({ url, account, headers: headers(account.fields.token), signal }),
      { signal },
    ),
  }),
);
