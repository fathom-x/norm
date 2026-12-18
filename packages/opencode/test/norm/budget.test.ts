import { test, expect, beforeEach, afterEach, describe } from "bun:test"
import { Norm } from "@/norm/norm"
import { NormBudget } from "@opencode-ai/core/norm-budget"
import { Global } from "@opencode-ai/core/global"
import path from "path"
import fs from "fs/promises"
import os from "os"

const authFile = () => path.join(Global.Path.data, "auth.json")
const markerFile = () => path.join(Global.Path.data, "overpay-key.json")

describe("NormBudget storage", () => {
  beforeEach(() => fs.rm(NormBudget.file(), { force: true }))
  afterEach(() => fs.rm(NormBudget.file(), { force: true }))

  test("a conversation without an entry gets the default budget", async () => {
    expect(await NormBudget.get("ses_new")).toBe(NormBudget.DEFAULT_CONVERSATION_BUDGET_USD)
  })

  test("set/get round-trips a limit and 'no limit'", async () => {
    await NormBudget.set("ses_a", 5)
    await NormBudget.set("ses_b", null)
    expect(await NormBudget.get("ses_a")).toBe(5)
    expect(await NormBudget.get("ses_b")).toBeNull()
  })

  test("parse accepts amounts and off, rejects the rest", () => {
    expect(NormBudget.parse("5")).toBe(5)
    expect(NormBudget.parse("$2.50")).toBe(2.5)
    expect(NormBudget.parse(" off ")).toBeNull()
    expect(NormBudget.parse("unlimited")).toBeNull()
    expect(NormBudget.parse("five")).toBeUndefined()
    expect(NormBudget.parse("-1")).toBeUndefined()
    expect(NormBudget.parse("1.234")).toBeUndefined()
  })
})

describe("per-message limit", () => {
  beforeEach(() => fs.rm(NormBudget.requestMaxFile(), { force: true }))
  afterEach(() => fs.rm(NormBudget.requestMaxFile(), { force: true }))

  test("defaults to $1 and round-trips a limit and 'no limit'", async () => {
    expect(NormBudget.DEFAULT_REQUEST_MAX_USD).toBe(1)
    expect(await NormBudget.getRequestMax()).toBe(1)
    await NormBudget.setRequestMax(0.25)
    expect(await NormBudget.getRequestMax()).toBe(0.25)
    await NormBudget.setRequestMax(null)
    expect(await NormBudget.getRequestMax()).toBeNull()
  })

  test("overpay requests carry the per-message limit and the conversation's remaining budget", async () => {
    const { NormOwalletPlugin } = await import("@/plugin/norm")
    const client = {
      session: {
        get: async ({ path: { id } }: any) => ({ data: { id } }),
        children: async () => ({ data: [] }),
        messages: async () => ({ data: [{ info: { role: "assistant", cost: 0.5 } }] }),
      },
    }
    // Build the hooks without the owallet bootstrap, then enable norm to call them.
    process.env.NORMAN_DISABLE = "1"
    const hooks = await NormOwalletPlugin({ client } as any)
    delete process.env.NORMAN_DISABLE
    const call = async () => {
      const output = { headers: {} as Record<string, string> }
      await hooks["chat.headers"]!({ sessionID: "ses_h", model: { providerID: Norm.PROVIDER_ID } } as any, output)
      return output.headers
    }
    try {
      await NormBudget.set("ses_h", 2)
      await NormBudget.setRequestMax(0.25)
      const headers = await call()
      expect(headers[NormBudget.REQUEST_MAX_HEADER]).toBe("0.25")
      expect(headers[NormBudget.SPEND_LIMIT_HEADER]).toBe("1.50")
      // "off" sends no per-message limit.
      await NormBudget.setRequestMax(null)
      expect((await call())[NormBudget.REQUEST_MAX_HEADER]).toBeUndefined()
    } finally {
      await fs.rm(NormBudget.file(), { force: true })
    }
  })
})

describe("order sessions", () => {
  // root ── child ── grandchild
  const parents: Record<string, string | undefined> = { ses_child: "ses_root", ses_grand: "ses_child" }
  const client = {
    session: {
      get: async ({ path: { id } }: any) => ({ data: { id, parentID: parents[id] } }),
      children: async () => ({ data: [] }),
      messages: async () => ({ data: [] }),
    },
  }

  test("a subagent's orders are filed under the conversation's root", async () => {
    Norm.trackOrderSessions(Norm.sessionAccess(client))
    expect(await Norm.orderSessionID("ses_root")).toBe("ses_root")
    expect(await Norm.orderSessionID("ses_grand")).toBe("ses_root")
  })

  test("owallet tool calls carry the conversation; other servers' do not", async () => {
    Norm.trackOrderSessions(Norm.sessionAccess(client))
    delete process.env.NORMAN_DISABLE
    try {
      expect(await Norm.mcpCallMeta("owallet_get_wallet_orders", "ses_grand")).toEqual({
        [Norm.MCP_SESSION_META]: "ses_root",
      })
      expect(await Norm.mcpCallMeta("github_create_issue", "ses_grand")).toBeUndefined()
      process.env.NORMAN_DISABLE = "1"
      expect(await Norm.mcpCallMeta("owallet_get_wallet_orders", "ses_grand")).toBeUndefined()
    } finally {
      process.env.NORMAN_DISABLE = "1"
    }
  })

  test("chat requests name the root as the session their orders belong to", async () => {
    const { NormOwalletPlugin } = await import("@/plugin/norm")
    process.env.NORMAN_DISABLE = "1"
    const hooks = await NormOwalletPlugin({ client } as any)
    delete process.env.NORMAN_DISABLE
    try {
      const output = { headers: {} as Record<string, string> }
      await hooks["chat.headers"]!({ sessionID: "ses_grand", model: { providerID: Norm.PROVIDER_ID } } as any, output)
      // The turn's own id still keys provider routing and the prompt cache.
      expect(output.headers["x-session-id"]).toBe("ses_grand")
      expect(output.headers[Norm.ORDER_SESSION_HEADER]).toBe("ses_root")
    } finally {
      process.env.NORMAN_DISABLE = "1"
    }
  })
})

describe("NormBudget.status", () => {
  beforeEach(() => fs.rm(NormBudget.file(), { force: true }))
  afterEach(() => fs.rm(NormBudget.file(), { force: true }))

  // root ─┬─ child ── grandchild
  //       └─ child2
  const tree = {
    parent: { child: "root", child2: "root", grandchild: "child" } as Record<string, string>,
    children: { root: ["child", "child2"], child: ["grandchild"] } as Record<string, string[]>,
    cost: { root: 0.5, child: 0.25, child2: 0.1, grandchild: 0.15 } as Record<string, number>,
  }
  const access: NormBudget.SessionAccess = {
    parentOf: async (id) => tree.parent[id],
    childrenOf: async (id) => tree.children[id] ?? [],
    costOf: async (id) => tree.cost[id] ?? 0,
  }

  test("a subagent session counts against its root conversation's budget", async () => {
    await NormBudget.set("root", 2)
    const status = await NormBudget.status(access, "grandchild")
    expect(status.root).toBe("root")
    expect(status.spent).toBeCloseTo(1.0)
    expect(status.remaining).toBeCloseTo(1.0)
  })

  test("remaining never goes negative, and 'no limit' has none", async () => {
    await NormBudget.set("root", 0.5)
    expect((await NormBudget.status(access, "root")).remaining).toBe(0)
    await NormBudget.set("root", null)
    expect((await NormBudget.status(access, "root")).remaining).toBeNull()
  })
})

describe("norm's provider key", () => {
  let home: string
  let server: ReturnType<typeof Bun.serve>
  let saved: Record<string, string | undefined>
  let savedAuth: string | undefined
  const VARS = ["HOME", "PATH", "NORMAN_OWALLET_URL", "OWALLET_PASSWORD", "NORMAN_HOME", "OWALLET_DB_PATH", "OWALLET_HOME", "NORMAN_DISABLE"]
  // Which keys the fake owallet says can spend.
  let spendKeys: Set<string>

  const argsLog = () => path.join(home, "owallet-args.log")

  beforeEach(async () => {
    home = await fs.mkdtemp(path.join(os.tmpdir(), "norm-key-test-"))
    saved = Object.fromEntries(VARS.map((k) => [k, process.env[k]]))
    for (const k of ["NORMAN_HOME", "OWALLET_DB_PATH", "OWALLET_HOME", "NORMAN_DISABLE"]) delete process.env[k]
    process.env.HOME = home
    process.env.PATH = path.join(home, "nowhere")
    process.env.OWALLET_PASSWORD = "pw"
    spendKeys = new Set(["owk_minted_spend_key_0001"])

    // Fake owallet: logs argv, mints a fixed spend key, no version output
    // (so the stale-serve check leaves the fake server alone).
    const bin = path.join(home, ".norm", "bin", "owallet")
    await fs.mkdir(path.dirname(bin), { recursive: true })
    await fs.writeFile(
      bin,
      `#!/bin/sh\necho "$@" >> "${argsLog()}"\ncase "$1" in provider-key) echo '{"key":"owk_minted_spend_key_0001"}' ;; esac\n`,
      { mode: 0o755 },
    )
    await fs.mkdir(path.join(home, ".owallet"), { recursive: true })
    await fs.writeFile(path.join(home, ".owallet", "owallet.db"), "")

    server = Bun.serve({
      port: 0,
      fetch(req) {
        const url = new URL(req.url)
        if (url.pathname !== "/v1/status") return new Response("ok")
        const key = (req.headers.get("authorization") ?? "").replace(/^Bearer /, "")
        return Response.json({ key_can_spend: spendKeys.has(key) })
      },
    })
    process.env.NORMAN_OWALLET_URL = `http://127.0.0.1:${server.port}`

    savedAuth = await fs.readFile(authFile(), "utf8").catch(() => undefined)
    await fs.rm(authFile(), { force: true })
    await fs.rm(markerFile(), { force: true })
    await fs.rm(path.join(Global.Path.data, "owallet-binary.json"), { force: true })
  })

  afterEach(async () => {
    server.stop(true)
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete process.env[k]
      else process.env[k] = v
    }
    await fs.rm(markerFile(), { force: true })
    if (savedAuth === undefined) await fs.rm(authFile(), { force: true })
    else await fs.writeFile(authFile(), savedAuth)
    await fs.rm(home, { recursive: true, force: true })
  })

  const writeAuth = (key: string) =>
    fs.writeFile(authFile(), JSON.stringify({ overpay: { type: "api", key } }), { mode: 0o600 })
  const storedKey = async () => JSON.parse(await fs.readFile(authFile(), "utf8")).overpay.key
  const mintCalls = async () =>
    (await fs.readFile(argsLog(), "utf8").catch(() => "")).split("\n").filter((l) => l.startsWith("provider-key"))

  test("a fresh install mints a spend-scoped key with the daily budget", async () => {
    await Norm.bootstrap()
    expect(await storedKey()).toBe("owk_minted_spend_key_0001")
    const [call] = await mintCalls()
    expect(call).toContain("--spend")
    expect(call).toContain(`--budget-usd ${NormBudget.DEFAULT_DAILY_BUDGET_USD}`)
  })

  test("the chat-only key an older norm minted is replaced once", async () => {
    await writeAuth("owk_old_chat_only_key_999")
    await Norm.bootstrap()
    expect(await storedKey()).toBe("owk_minted_spend_key_0001")
    expect(await mintCalls()).toHaveLength(1)
    // Now spend-capable: a second launch leaves it alone.
    await Norm.bootstrap()
    expect(await mintCalls()).toHaveLength(1)
  })

  test("a key the user supplied is never replaced, even if chat-only", async () => {
    await writeAuth("owk_user_pasted_key_5555")
    // norm previously minted a different key.
    await fs.writeFile(markerFile(), JSON.stringify({ fingerprint: "owk_minted_x" }))
    await Norm.bootstrap()
    expect(await storedKey()).toBe("owk_user_pasted_key_5555")
    expect(await mintCalls()).toHaveLength(0)
  })

  test("an existing spend-capable key is kept", async () => {
    spendKeys.add("owk_already_spend_capable")
    await writeAuth("owk_already_spend_capable")
    await Norm.bootstrap()
    expect(await storedKey()).toBe("owk_already_spend_capable")
    expect(await mintCalls()).toHaveLength(0)
  })

  test("`debug norm` reports the serve and key status without the key itself", async () => {
    spendKeys.add("owk_already_spend_capable")
    await writeAuth("owk_already_spend_capable")
    const report = await Norm.diagnose()
    expect(report.owallet.serve_reachable).toBe(true)
    expect(report.owallet.db_exists).toBe(true)
    expect(report.provider_key).toEqual({ fingerprint: "owk_already_" })
    expect(report.status).toEqual({ key_can_spend: true })
    expect(JSON.stringify(report)).not.toContain("owk_already_spend_capable")
    // Read-only: nothing minted.
    expect(await mintCalls()).toHaveLength(0)
  })

  test("`debug norm` with no key and no serve says so", async () => {
    server.stop(true)
    const report = await Norm.diagnose()
    expect(report.owallet.serve_reachable).toBe(false)
    expect(report.provider_key).toBeNull()
    expect(report.status).toBeNull()
    expect(report.models).toBeNull()
  })
})

describe("server-side session access", () => {
  test("sums only assistant costs and follows parents/children via the v1 client", async () => {
    const client = {
      session: {
        get: async ({ path: { id } }: any) => ({ data: { id, parentID: id === "kid" ? "root" : undefined } }),
        children: async ({ path: { id } }: any) => ({ data: id === "root" ? [{ id: "kid" }] : [] }),
        messages: async ({ path: { id } }: any) => ({
          data: [
            { info: { role: "user", cost: 99 } },
            { info: { role: "assistant", cost: id === "root" ? 0.3 : 0.2 } },
          ],
        }),
      },
    }
    const status = await NormBudget.status(Norm.sessionAccess(client), "kid")
    expect(status.root).toBe("root")
    expect(status.spent).toBeCloseTo(0.5)
  })
})

describe("turn cost from owallet's usage", () => {
  test("wallet-tool spend counts toward the turn's cost", async () => {
    const { overpayChargedCents } = await import("@/session/llm/ai-sdk")
    expect(overpayChargedCents({ usage: { charged_cents: 3 } })).toBe(3)
    expect(overpayChargedCents({ usage: { charged_cents: 3, wallet_spent_cents: 500 } })).toBe(503)
    // Older owallet without the field, or junk values, fall back to charged_cents.
    expect(overpayChargedCents({ usage: { charged_cents: 3, wallet_spent_cents: -7 } })).toBe(3)
    expect(overpayChargedCents({ usage: {} })).toBeUndefined()
  })
})

describe("owallet MCP purchases", () => {
  let saved: string | undefined
  beforeEach(async () => {
    saved = process.env.NORMAN_DISABLE
    await fs.rm(NormBudget.file(), { force: true })
  })
  afterEach(async () => {
    if (saved === undefined) delete process.env.NORMAN_DISABLE
    else process.env.NORMAN_DISABLE = saved
    await fs.rm(NormBudget.file(), { force: true })
  })

  // The plugin with a fake v1 client whose one session has spent $0.50.
  // Built with the layer off so bootstrap does nothing, then turned on.
  const plugin = async () => {
    const { NormOwalletPlugin } = await import("@/plugin/norm")
    const client = {
      session: {
        get: async () => ({ data: {} }),
        children: async () => ({ data: [] }),
        messages: async () => ({ data: [{ info: { role: "assistant", cost: 0.5 } }] }),
      },
    }
    process.env.NORMAN_DISABLE = "1"
    const hooks = await NormOwalletPlugin({ client } as any)
    delete process.env.NORMAN_DISABLE
    return hooks
  }

  test("each owallet tool call carries the conversation's remaining budget", async () => {
    const hooks = await plugin()
    await NormBudget.set("ses_buy", 2)
    const output: { args: any; meta?: Record<string, unknown> } = { args: {} }
    await hooks["tool.execute.before"]!({ tool: "owallet_amazon_search", sessionID: "ses_buy", callID: "c1" }, output)
    expect(output.meta).toEqual({ [Norm.MCP_SPEND_LIMIT_META]: 1.5 })

    // Other tools, and a conversation with no limit, send nothing.
    const other: { args: any; meta?: Record<string, unknown> } = { args: {} }
    await hooks["tool.execute.before"]!({ tool: "github_search", sessionID: "ses_buy", callID: "c2" }, other)
    expect(other.meta).toBeUndefined()
    await NormBudget.set("ses_buy", null)
    const unlimited: { args: any; meta?: Record<string, unknown> } = { args: {} }
    await hooks["tool.execute.before"]!(
      { tool: "owallet_amazon_search", sessionID: "ses_buy", callID: "c3" },
      unlimited,
    )
    expect(unlimited.meta).toBeUndefined()
  })

  test("what an owallet tool call spent lands where the processor counts it", async () => {
    const hooks = await plugin()
    const result = { title: "", output: "", metadata: undefined as any, _meta: { "owallet/spent_cents": 3 } }
    await hooks["tool.execute.after"]!({ tool: "owallet_amazon_search", sessionID: "s", callID: "c", args: {} }, result)
    expect(result.metadata).toEqual({ overpay: { chargedCents: 3 } })

    // Another MCP server's `_meta` is not owallet's to interpret.
    const other = { title: "", output: "", metadata: undefined as any, _meta: { "owallet/spent_cents": 3 } }
    await hooks["tool.execute.after"]!({ tool: "github_search", sessionID: "s", callID: "c", args: {} }, other)
    expect(other.metadata).toBeUndefined()
  })

  test("mcpSpentCents reads only a sane spent amount", () => {
    expect(Norm.mcpSpentCents({ _meta: { "owallet/spent_cents": 0 } })).toBe(0)
    expect(Norm.mcpSpentCents({ _meta: { "owallet/spent_cents": -1 } })).toBeUndefined()
    expect(Norm.mcpSpentCents({ _meta: { "owallet/spent_cents": "3" } })).toBeUndefined()
    expect(Norm.mcpSpentCents({ content: [] })).toBeUndefined()
  })
})
