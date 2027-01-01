import { defineProvider, object, secrets, string } from "apps";
import { mcpHealth } from "apps/mcp";
import { headers, url } from "./connection";

export const provider = defineProvider({
  name: "WhatsApp Desktop",
  auth: {
    apiKey: secrets({ label: "Local bridge key", fields: object({ token: string({ minLength: 1 }) }) }),
  },
  health: (check) => mcpHealth(check, { url, headers: headers(check.account.fields.token) }),
});
