// mdrv-oc-arbiter.mjs — feed the mdrv-oc arbiter from inside OpenCode and
// move a failing session off its provider.
//
// On every provider failure OpenCode considers retrying (the "retry" hook):
//
//   1. Append one JSON line to mdrv-oc's failure inbox,
//      <state>/arbiter-failures.jsonl: {"provider","at_ms","error"}.
//      The mdrv-oc daemon drains it every tick; two failures of the same
//      provider within 10 minutes mark it down for 10 minutes (the circuit
//      breaker), so the arbiter's pick skips it and the agents' defaults
//      re-patch onto whatever still works.
//
//   2. From the first retry onward, ask mdrv-oc to move THIS session to
//      whatever the arbiter currently picks: `mdrv-oc arbiter switch --auto
//      --session <id>`. Idempotent, allowlist-checked, and recorded in
//      mdrv-oc's own state so the daemon does not fight it.
//
// The hook never vetoes OpenCode's own retry policy and never throws into
// the host: everything here is best-effort, and problems land in the server
// log as "[mdrv-oc-arbiter] …". Only payment/quota failures (402, 429,
// "reached its limit", insufficient coins, …) are reported — transient 5xx
// and network blips stay OpenCode's business.
//
// OpenCode 2 shape, as on this machine: a single file under
// ~/.config/opencode/plugins/, default export { id, setup }, hooks via
// ctx.session.hook(name, callback). Install with
// `mdrv-oc arbiter plugin` (rewrites the file; --force to overwrite).

import { appendFile, mkdir } from "node:fs/promises";
import { execFile } from "node:child_process";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { promisify } from "node:util";

const PLUGIN_ID = "mdrv-oc-arbiter";
const INBOX_NAME = "arbiter-failures.jsonl";
const MDRV_OC_BIN = process.env.MDRV_OC_BIN || "mdrv-oc";
const SWITCH_TIMEOUT_MS = 15_000;

// Failures worth telling the breaker about.
const QUALIFYING_STATUS = new Set([402, 429]);
const QUALIFYING_TEXT =
  /reached its limit|insufficient|quota|exceeded|balance|coins/i;

// The state dir mdrv-oc writes to ($MDRV_OC_STATE_DIR wins), so the plugin
// and the daemon agree on the inbox even when XDG moves.
function inboxPath() {
  const base = process.env.MDRV_OC_STATE_DIR
    ? process.env.MDRV_OC_STATE_DIR
    : process.env.XDG_STATE_HOME
      ? join(process.env.XDG_STATE_HOME, "mdrv-oc")
      : join(homedir(), ".local", "state", "mdrv-oc");
  return join(base, INBOX_NAME);
}

function record(inbox, line) {
  return mkdir(dirname(inbox), { recursive: true })
    .then(() => appendFile(inbox, JSON.stringify(line) + "\n"))
    .catch((error) => {
      console.error(`[${PLUGIN_ID}] cannot write ${inbox}:`, error?.message ?? error);
    });
}

function switchSession(sessionID) {
  return promisify(execFile)(
    MDRV_OC_BIN,
    ["arbiter", "switch", "--auto", "--session", sessionID],
    { timeout: SWITCH_TIMEOUT_MS },
  ).catch((error) => {
    console.error(`[${PLUGIN_ID}] arbiter switch failed:`, error?.message ?? error);
  });
}

async function setup(ctx) {
  const inbox = inboxPath();

  // Fail-open registration, the same pattern as the other plugins here: a
  // hook that cannot register must not take the whole plugin down.
  const register = async (domain, name, callback) => {
    try {
      if (domain && typeof domain.hook === "function") await domain.hook(name, callback);
    } catch (error) {
      console.error(`[${PLUGIN_ID}] cannot register ${name}:`, error?.message ?? error);
    }
  };

  await register(ctx?.session, "retry", async (event) => {
    try {
      const status = event?.error?.status;
      const text = `${event?.error?.type ?? ""} ${event?.error?.message ?? ""}`
        .replace(/\s+/g, " ")
        .trim();
      const provider = String(event?.model?.providerID ?? "");
      const sessionID = String(event?.sessionID ?? "");
      if (!provider || !sessionID) return;
      if (!QUALIFYING_STATUS.has(status) && !QUALIFYING_TEXT.test(text)) return;

      await record(inbox, {
        provider,
        at_ms: Date.now(),
        error: text.slice(0, 300) || null,
      });

      // Attempt 1 is the request itself; from the first retry onward the
      // provider has failed at least once, so start moving. The switch is
      // a no-op once the session is on the target.
      if ((event?.attempt ?? 1) >= 2) await switchSession(sessionID);
    } catch (error) {
      console.error(`[${PLUGIN_ID}]`, error?.message ?? error);
    }
  });
}

export default { id: PLUGIN_ID, setup };
