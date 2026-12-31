import { test, expect, beforeEach, afterEach, describe } from "bun:test"
import { Norm } from "@/norm/norm"
import { Global } from "@opencode-ai/core/global"
import path from "path"
import fs from "fs/promises"
import os from "os"
import { existsSync } from "fs"
import { NormOwalletUrl } from "@opencode-ai/core/norm-owallet-url"
import { WalletKeychain } from "@/norm/keychain"

// The bundled path derives from $HOME and the system path from $PATH, so each
// test builds a disposable home + PATH and restores the real ones after.
let home: string
let originalHome: string | undefined
let originalPath: string | undefined
let originalDisable: string | undefined
// NORMAN_HOME, NORMAN_OWALLET_URL and owallet's own vars redirect the paths and
// URL under test; a developer with any of them exported would otherwise see
// these tests resolve into their own sandbox.
const SANDBOX_VARS = [
  "NORMAN_HOME",
  "NORMAN_OWALLET_URL",
  "OWALLET_HOME",
  "OWALLET_DB_PATH",
  "OWALLET_CONFIG_DIR",
  "OVERPAY_URL",
  "OVERPAY_RAILS_URL",
  "OVERPAY_RAILS_URL_PROD",
  "OVERPAY_RAILS_URL_STAGING",
  "NORMAN_OWALLET_ENV",
] as const
let originalSandbox: Record<string, string | undefined> = {}

/** An in-memory stand-in for the OS keychain, so tests never touch the real one. */
function memoryKeychain() {
  const entries = new Map<string, string>()
  const store: WalletKeychain.Store = {
    get: async (name) => entries.get(name) ?? null,
    set: async (name, value) => void entries.set(name, value),
    delete: async (name) => entries.delete(name),
  }
  return { entries, store }
}

async function makeBinary(file: string) {
  await fs.mkdir(path.dirname(file), { recursive: true })
  await fs.writeFile(file, "#!/bin/sh\n", { mode: 0o755 })
}

beforeEach(async () => {
  home = await fs.mkdtemp(path.join(os.tmpdir(), "norm-owallet-test-"))
  originalHome = process.env.HOME
  originalPath = process.env.PATH
  originalDisable = process.env.NORMAN_DISABLE
  process.env.HOME = home
  process.env.PATH = path.join(home, "elsewhere")
  originalSandbox = Object.fromEntries(SANDBOX_VARS.map((key) => [key, process.env[key]]))
  for (const key of SANDBOX_VARS) delete process.env[key]
  // No keychain unless a test hands one in: the real one is the developer's.
  WalletKeychain.setForTest(null)
  await fs.rm(path.join(Global.Path.data, "owallet-binary.json"), { force: true })
  await fs.rm(path.join(Global.Path.data, "owallet-setup.json"), { force: true })
  await fs.rm(path.join(Global.Path.data, "owallet-ports.json"), { force: true })
})

afterEach(async () => {
  WalletKeychain.setForTest(undefined)
  if (originalHome === undefined) delete process.env.HOME
  else process.env.HOME = originalHome
  if (originalPath === undefined) delete process.env.PATH
  else process.env.PATH = originalPath
  if (originalDisable === undefined) delete process.env.NORMAN_DISABLE
  else process.env.NORMAN_DISABLE = originalDisable
  for (const key of SANDBOX_VARS) {
    const value = originalSandbox[key]
    if (value === undefined) delete process.env[key]
    else process.env[key] = value
  }
  await fs.rm(path.join(Global.Path.data, "owallet-binary.json"), { force: true })
  await fs.rm(path.join(Global.Path.data, "owallet-setup.json"), { force: true })
  await fs.rm(home, { recursive: true, force: true })
})

const bundled = () => path.join(home, ".norm", "bin", "owallet")
const system = () => path.join(home, "elsewhere", "owallet")

test("resolveOwalletBinary prefers a pre-existing install when no choice is recorded", async () => {
  await makeBinary(bundled())
  await makeBinary(system())
  expect(Norm.resolveOwalletBinary(undefined)).toBe(system())
})

test("resolveOwalletBinary honors the recorded choice", async () => {
  await makeBinary(bundled())
  await makeBinary(system())
  expect(Norm.resolveOwalletBinary("bundled")).toBe(bundled())
  expect(Norm.resolveOwalletBinary("system")).toBe(system())
})

test("resolveOwalletBinary falls back when the chosen binary is gone", async () => {
  await makeBinary(bundled())
  expect(Norm.resolveOwalletBinary("system")).toBe(bundled())
  await fs.rm(bundled())
  await makeBinary(system())
  expect(Norm.resolveOwalletBinary("bundled")).toBe(system())
})

test("choice roundtrips through the state file", async () => {
  expect(await Norm.readOwalletChoice()).toBeUndefined()
  await Norm.recordOwalletChoice("bundled")
  expect(await Norm.readOwalletChoice()).toBe("bundled")
})

test("needsOwalletChoice once a pre-existing install appears and nothing is recorded", async () => {
  delete process.env.NORMAN_DISABLE
  expect(await Norm.needsOwalletChoice()).toBe(false)
  // A bundled copy alone is not a choice — it's the only option.
  await makeBinary(bundled())
  expect(await Norm.needsOwalletChoice()).toBe(false)
  // A pre-existing install is enough even without the bundled copy on disk:
  // the installer only fetches the bundled one after a "bundled" choice is
  // recorded, so the prompt must not wait for it.
  await fs.rm(bundled())
  await makeBinary(system())
  expect(await Norm.needsOwalletChoice()).toBe(true)
  await makeBinary(bundled())
  expect(await Norm.needsOwalletChoice()).toBe(true)
  await Norm.recordOwalletChoice("system")
  expect(await Norm.needsOwalletChoice()).toBe(false)
})

test("needsWalletSetup wants a binary, no DB, and no prior decline", async () => {
  delete process.env.NORMAN_DISABLE
  // No owallet binary anywhere: nothing could create the wallet.
  expect(await Norm.needsWalletSetup()).toBe(false)
  await makeBinary(bundled())
  expect(await Norm.needsWalletSetup()).toBe(true)
  // An existing wallet database means there is nothing to set up.
  const db = path.join(home, ".owallet", "owallet.db")
  await fs.mkdir(path.dirname(db), { recursive: true })
  await fs.writeFile(db, "")
  expect(await Norm.needsWalletSetup()).toBe(false)
  // A recorded decline silences the offer for good.
  await fs.rm(db)
  expect(await Norm.needsWalletSetup()).toBe(true)
  await Norm.recordWalletSetupDeclined()
  expect(await Norm.needsWalletSetup()).toBe(false)
  expect(await Norm.readWalletSetupDeclined()).toBe(true)
})

test("auto-setup marker roundtrips and drives the default password", async () => {
  const originalPassword = process.env.OWALLET_PASSWORD
  delete process.env.OWALLET_PASSWORD
  try {
    expect(await Norm.readAutoSetupDefaultPassword()).toBe(false)

    // A wallet auto-created under an exported OWALLET_PASSWORD records
    // autoSetup without the default-password marker: nothing to restore.
    await Norm.recordAutoSetup(false)
    expect(await Norm.readAutoSetupDefaultPassword()).toBe(false)
    await Norm.applyAutoSetupPassword()
    expect(process.env.OWALLET_PASSWORD).toBeUndefined()

    // Default-password auto-setup restores the password on later launches…
    await Norm.recordAutoSetup(true)
    expect(await Norm.readAutoSetupDefaultPassword()).toBe(true)
    await Norm.applyAutoSetupPassword()
    // Read through a fresh lookup: TS narrows the direct property access to
    // undefined after the delete above (it can't see the mutation inside
    // applyAutoSetupPassword).
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe(Norm.DEFAULT_OWALLET_PASSWORD)

    // …but never overrides one the user exported themselves.
    process.env.OWALLET_PASSWORD = "user-picked"
    await Norm.applyAutoSetupPassword()
    expect(process.env.OWALLET_PASSWORD).toBe("user-picked")
  } finally {
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
})

test("the wallet password Norman keeps unlocks every launch", async () => {
  const originalPassword = process.env.OWALLET_PASSWORD
  delete process.env.OWALLET_PASSWORD
  try {
    // Beside the database, so it moves with the wallet and the sandbox.
    expect(path.dirname(Norm.walletPasswordFile())).toBe(path.dirname(Norm.owalletDbPath()))
    expect(await Norm.readStoredWalletPassword()).toBeUndefined()

    const generated = Norm.generateWalletPassword()
    expect(generated.length).toBeGreaterThanOrEqual(40)
    expect(Norm.generateWalletPassword()).not.toBe(generated)

    await Norm.storeWalletPassword(generated)
    expect(await Norm.readStoredWalletPassword()).toBe(generated)
    if (process.platform !== "win32") {
      expect((await fs.stat(Norm.walletPasswordFile())).mode & 0o777).toBe(0o600)
    }

    // It wins over the legacy default…
    await Norm.recordAutoSetup(true)
    await Norm.applyAutoSetupPassword()
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe(generated)

    // …and an exported password wins over it.
    process.env.OWALLET_PASSWORD = "user-picked"
    await Norm.applyAutoSetupPassword()
    expect(process.env.OWALLET_PASSWORD).toBe("user-picked")

    // With no terminal, the launch unlock still applies it and never asks.
    delete process.env.OWALLET_PASSWORD
    delete process.env.NORMAN_DISABLE
    let asked = false
    const ask = async () => {
      asked = true
      return ""
    }
    await Norm.ensureServePassword(ask, ask)
    expect(asked).toBe(false)
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe(generated)
  } finally {
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
})

test("a generated password goes into the keychain where there is one, not a file", async () => {
  const keychain = memoryKeychain()
  WalletKeychain.setForTest(keychain.store)
  const generated = Norm.generateWalletPassword()
  expect(await Norm.storeWalletPassword(generated)).toBe("keychain")
  expect(existsSync(Norm.walletPasswordFile())).toBe(false)
  expect(keychain.entries.get(path.resolve(Norm.owalletDbPath()))).toBe(generated)
  expect(await Norm.readStoredWalletPassword()).toBe(generated)

  // Without one it falls back to the file, unless told not to.
  WalletKeychain.setForTest(null)
  expect(await Norm.storeWalletPassword("chosen", { file: false })).toBeUndefined()
  expect(existsSync(Norm.walletPasswordFile())).toBe(false)
  expect(await Norm.storeWalletPassword(generated)).toBe("file")
  expect(await Norm.readStoredWalletPassword()).toBe(generated)
})

test("a password an older Norman left in the file moves into the keychain", async () => {
  await fs.mkdir(path.dirname(Norm.walletPasswordFile()), { recursive: true })
  await fs.writeFile(Norm.walletPasswordFile(), "left-behind\n", { mode: 0o600 })
  const keychain = memoryKeychain()
  WalletKeychain.setForTest(keychain.store)

  // `norman debug norman` reads without moving anything.
  expect(await Norm.readStoredWalletPassword({ migrate: false })).toBe("left-behind")
  expect(existsSync(Norm.walletPasswordFile())).toBe(true)

  expect(await Norm.readStoredWalletPassword()).toBe("left-behind")
  expect(existsSync(Norm.walletPasswordFile())).toBe(false)
  expect(await Norm.readStoredWalletPassword()).toBe("left-behind")
})

test("a NORMAN_HOME sandbox never uses the keychain", async () => {
  const keychain = memoryKeychain()
  WalletKeychain.setForTest(keychain.store)
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  expect(await Norm.storeWalletPassword("generated")).toBe("file")
  expect(keychain.entries.size).toBe(0)
  expect(Norm.walletPasswordFile().startsWith(process.env.NORMAN_HOME)).toBe(true)
})

describe("a wallet with a password of its own", () => {
  let tty: { stdin: boolean | undefined; stdout: boolean | undefined }
  let originalPassword: string | undefined
  beforeEach(async () => {
    tty = { stdin: process.stdin.isTTY, stdout: process.stdout.isTTY }
    originalPassword = process.env.OWALLET_PASSWORD
    delete process.env.OWALLET_PASSWORD
    delete process.env.NORMAN_DISABLE
    ;(process.stdin as any).isTTY = true
    ;(process.stdout as any).isTTY = true
    // `owallet provider-key list` unlocks only with "secret".
    await fs.mkdir(path.dirname(system()), { recursive: true })
    await fs.writeFile(system(), '#!/bin/sh\n[ "$OWALLET_PASSWORD" = "secret" ]\n', { mode: 0o755 })
    await fs.mkdir(path.dirname(Norm.owalletDbPath()), { recursive: true })
    await fs.writeFile(Norm.owalletDbPath(), "")
  })
  afterEach(() => {
    ;(process.stdin as any).isTTY = tty.stdin
    ;(process.stdout as any).isTTY = tty.stdout
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  })

  function answers(secret: string[], plain: string[]) {
    const asked: string[] = []
    return {
      asked,
      askSecret: async (prompt: string) => (asked.push(prompt), secret.shift() ?? ""),
      ask: async (prompt: string) => (asked.push(prompt), plain.shift() ?? ""),
    }
  }

  test("is kept in the keychain when the owner says yes, never in a file", async () => {
    const keychain = memoryKeychain()
    WalletKeychain.setForTest(keychain.store)
    const io = answers(["wrong", "secret"], [""])
    await Norm.ensureServePassword(io.askSecret, io.ask)
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe("secret")
    expect(io.asked.at(-1)).toContain("Remember it in")
    expect(keychain.entries.get(path.resolve(Norm.owalletDbPath()))).toBe("secret")
    expect(existsSync(Norm.walletPasswordFile())).toBe(false)

    // The next launch reads it from the keychain without asking.
    delete process.env.OWALLET_PASSWORD
    const next = answers([], [])
    await Norm.ensureServePassword(next.askSecret, next.ask)
    expect(next.asked).toEqual([])
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe("secret")
  })

  test("is not kept when the owner says no", async () => {
    const keychain = memoryKeychain()
    WalletKeychain.setForTest(keychain.store)
    const io = answers(["secret"], ["n"])
    await Norm.ensureServePassword(io.askSecret, io.ask)
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe("secret")
    expect(keychain.entries.size).toBe(0)
    expect(existsSync(Norm.walletPasswordFile())).toBe(false)
  })

  test("without a keychain is used for this launch only, and not offered for keeping", async () => {
    const io = answers(["secret"], [])
    await Norm.ensureServePassword(io.askSecret, io.ask)
    expect(process.env["OWALLET_PASSWORD"] as string | undefined).toBe("secret")
    expect(io.asked).toEqual(["Wallet password: "])
    expect(existsSync(Norm.walletPasswordFile())).toBe(false)
  })
})

test("needsWalletSetup respects NORMAN_DISABLE", async () => {
  process.env.NORMAN_DISABLE = "1"
  await makeBinary(bundled())
  expect(await Norm.needsWalletSetup()).toBe(false)
})

test("needsOwalletChoice respects NORMAN_DISABLE", async () => {
  process.env.NORMAN_DISABLE = "1"
  await makeBinary(system())
  await makeBinary(bundled())
  expect(await Norm.needsOwalletChoice()).toBe(false)
})

test("system prompt addendum rides overpay models only", async () => {
  const { SystemPrompt } = await import("@/session/system")
  const overpay = { providerID: "overpay", api: { id: "default" } } as any
  const anthropic = { providerID: "anthropic", api: { id: "claude-sonnet-4" } } as any

  delete process.env.NORMAN_DISABLE
  expect(SystemPrompt.provider(overpay).some((part) => part.includes("Overpay marketplace"))).toBe(true)
  expect(SystemPrompt.provider(anthropic).some((part) => part.includes("Overpay marketplace"))).toBe(false)

  process.env.NORMAN_DISABLE = "1"
  expect(SystemPrompt.provider(overpay).some((part) => part.includes("Overpay marketplace"))).toBe(false)
})

// Claims a live session caught the prompt making falsely: that attached tools
// are the whole marketplace, that every read carries as_of, and silence on
// where deposit addresses live.
test("the model is told its name is Norman, an opencode fork", async () => {
  expect(Norm.systemPrompt()).toContain("Your name is Norman.")
  expect(Norm.systemPrompt()).toContain("say you are Norman, an opencode fork")

  // Every inherited prompt opens by naming the agent; none may still say OpenCode.
  const dir = path.join(import.meta.dir, "../../src/session/prompt")
  const names = ["anthropic", "beast", "codex", "default", "gemini", "gpt", "kimi", "meta", "trinity"]
  for (const name of names) {
    const renamed = Norm.renameAgent(await fs.readFile(path.join(dir, `${name}.txt`), "utf8"))
    expect(renamed.startsWith("You are Norman"), name).toBe(true)
  }
  // Through the real builder, for an overpay model only.
  const { SystemPrompt } = await import("@/session/system")
  const saved = process.env.NORMAN_DISABLE
  delete process.env.NORMAN_DISABLE
  try {
    const overpay = SystemPrompt.provider({ providerID: Norm.PROVIDER_ID, api: { id: "gpt-5" } } as any)
    expect(overpay[0].startsWith("You are Norman")).toBe(true)
    expect(overpay.at(-1)).toContain("Your name is Norman.")
    const other = SystemPrompt.provider({ providerID: "openai", api: { id: "gpt-5" } } as any)
    expect(other[0].startsWith("You are OpenCode")).toBe(true)
  } finally {
    if (saved === undefined) delete process.env.NORMAN_DISABLE
    else process.env.NORMAN_DISABLE = saved
  }
  // Only the opening line changes.
  expect(Norm.renameAgent("Docs: opencode.ai\nYou are opencode")).toBe("Docs: opencode.ai\nYou are opencode")
})

test("system prompt describes the catalog, addresses and paid-call retries honestly", () => {
  process.env.NORMAN_OWALLET_URL = "http://127.0.0.1:9999"
  try {
    const prompt = Norm.systemPrompt()
    expect(prompt).toContain("list_marketplace")
    expect(prompt).toContain("create_order, pay_order and get_order")
    expect(prompt).not.toContain("authoritative list of marketplace capabilities")
    expect(prompt).not.toContain("each carries an as_of")
    expect(prompt).toContain("http://127.0.0.1:9999/wallet")
    expect(prompt).toContain("USDC on\n  Base, Zcash or Bitcoin")
    expect(prompt).not.toContain("Lightning")
    expect(prompt).toContain("never re-buy")
  } finally {
    delete process.env.NORMAN_OWALLET_URL
  }
})

test("NORMAN_HOME moves the wallet db, the bundled binary and the serve port", async () => {
  const sandbox = path.join(home, "sandbox")
  const outside = Norm.owalletUrl()
  process.env.NORMAN_HOME = sandbox

  expect(Norm.normHome()).toBe(sandbox)
  expect(Norm.owalletDbPath()).toBe(path.join(sandbox, "owallet", "owallet.db"))
  expect(Norm.bundledOwalletPath()).toBe(path.join(sandbox, "bin", "owallet"))

  // Its own port: reusing the default would hand the sandbox whatever serve is
  // already running against the real wallet. Stable across launches — and a
  // leftover NORMAN_OWALLET_URL is ignored inside a sandbox for the same
  // reason (that is exactly how a sandboxed norm once reached the real
  // wallet's serve); it still wins outside one.
  const url = Norm.owalletUrl()
  expect(url).not.toBe(outside)
  expect(url).toBe(Norm.owalletUrl())
  expect(Number(new URL(url).port)).toBeGreaterThanOrEqual(8800)
  process.env.NORMAN_OWALLET_URL = "http://127.0.0.1:9999"
  try {
    expect(Norm.owalletUrl()).toBe(url)
    delete process.env.NORMAN_HOME
    expect(Norm.owalletUrl()).toBe("http://127.0.0.1:9999")
  } finally {
    delete process.env.NORMAN_OWALLET_URL
    process.env.NORMAN_HOME = sandbox
  }
})

test("NORMAN_HOME is a relative-safe absolute root", async () => {
  process.env.NORMAN_HOME = "./relative-sandbox"
  expect(Norm.normHome()).toBe(path.resolve("./relative-sandbox"))
  process.env.NORMAN_HOME = "  "
  expect(Norm.normHome()).toBeUndefined()
})

test("applySandboxEnv points owallet's own vars at the sandbox", async () => {
  // Without NORMAN_HOME it leaves the environment alone.
  Norm.applySandboxEnv()
  expect(process.env.OWALLET_DB_PATH).toBeUndefined()

  const sandbox = path.join(home, "sandbox")
  process.env.NORMAN_HOME = sandbox
  Norm.applySandboxEnv()
  const dir = path.join(sandbox, "owallet")
  expect(process.env.OWALLET_HOME).toBe(dir)
  expect(process.env.OWALLET_DB_PATH).toBe(path.join(dir, "owallet.db"))
  expect(process.env.OWALLET_CONFIG_DIR).toBe(dir)
  // `owallet init` scaffolds *.owallet config files into OWALLET_CONFIG_DIR
  // and won't create it itself.
  expect(existsSync(dir)).toBe(true)

  // An OWALLET_* pointing outside the sandbox is refused — a leftover export
  // from earlier experiments must not punch through the isolation.
  process.env.OWALLET_DB_PATH = "/somewhere/else.db"
  Norm.applySandboxEnv()
  expect(process.env.OWALLET_DB_PATH).toBe(path.join(dir, "owallet.db"))

  // A path already inside the sandbox is kept (sandbox-consistent).
  const custom = path.join(dir, "renamed.db")
  process.env.OWALLET_DB_PATH = custom
  Norm.applySandboxEnv()
  expect(process.env.OWALLET_DB_PATH).toBe(custom)
})

test("a sandbox wallet is set up independently of the real one", async () => {
  delete process.env.NORMAN_DISABLE
  const real = path.join(home, ".owallet", "owallet.db")
  await fs.mkdir(path.dirname(real), { recursive: true })
  await fs.writeFile(real, "")

  const sandbox = path.join(home, "sandbox")
  process.env.NORMAN_HOME = sandbox
  await makeBinary(Norm.bundledOwalletPath())
  // The real DB exists, but the sandbox's does not — so first-run setup runs,
  // and it runs against the sandbox.
  expect(await Norm.needsWalletSetup()).toBe(true)
  expect(Norm.owalletDbPath()).not.toBe(real)
})

test("a sandbox picks its owallet without prompting", async () => {
  delete process.env.NORMAN_DISABLE
  await makeBinary(system())
  const sandbox = path.join(home, "sandbox")
  process.env.NORMAN_HOME = sandbox

  // Nothing installed in the sandbox: fall through to the one on PATH, which
  // is what makes "fresh state, existing binary" a one-variable setup.
  expect(await Norm.needsOwalletChoice()).toBe(false)
  expect(Norm.resolveOwalletBinary(undefined)).toBe(system())

  // Once the sandbox has its own, that one wins — no prompt, no recorded choice.
  await makeBinary(Norm.bundledOwalletPath())
  expect(Norm.resolveOwalletBinary(undefined)).toBe(path.join(sandbox, "bin", "owallet"))
  expect(await Norm.needsOwalletChoice()).toBe(false)
})

test("overpay-authorized marker merges with the auto-setup marker", async () => {
  expect(await Norm.readOverpayAuthorized()).toBeUndefined()
  await Norm.recordAutoSetup(true)
  await Norm.recordOverpayAuthorized(false)
  // Both facts survive in the one setup file.
  expect(await Norm.readOverpayAuthorized()).toBe(false)
  expect(await Norm.readAutoSetupDefaultPassword()).toBe(true)
  await Norm.recordOverpayAuthorized(true)
  expect(await Norm.readOverpayAuthorized()).toBe(true)
})

test("isOwalletErrorText recognises owallet's in-stream error marker", () => {
  // Exactly what the title generator received when the wallet had no credits.
  expect(Norm.isOwalletErrorText('\n\n[owallet error] HTTP 422: {"error":"No available credits for this seller"}')).toBe(true)
  expect(Norm.isOwalletErrorText("[owallet error] no Overpay credits")).toBe(true)
  expect(Norm.isOwalletErrorText("Fixing the owallet error handler")).toBe(false)
  expect(Norm.isOwalletErrorText("Debug session")).toBe(false)
})

test("auto-started serves forward the session id where the marketplace accepts it", () => {
  const saved = { env: process.env.NORMAN_OWALLET_ENV, flag: process.env.OWALLET_V1_SESSION_ID }
  try {
    delete process.env.OWALLET_V1_SESSION_ID
    process.env.NORMAN_OWALLET_ENV = "staging"
    expect(Norm.serveEnv().OWALLET_V1_SESSION_ID).toBe("1")
    // Prod runs fathom-x/overpay#445 too.
    process.env.NORMAN_OWALLET_ENV = "prod"
    expect(Norm.serveEnv().OWALLET_V1_SESSION_ID).toBe("1")
    // An explicit setting always wins.
    process.env.NORMAN_OWALLET_ENV = "staging"
    process.env.OWALLET_V1_SESSION_ID = "0"
    expect(Norm.serveEnv().OWALLET_V1_SESSION_ID).toBe("0")
  } finally {
    for (const [key, value] of [
      ["NORMAN_OWALLET_ENV", saved.env],
      ["OWALLET_V1_SESSION_ID", saved.flag],
    ] as const) {
      if (value === undefined) delete process.env[key]
      else process.env[key] = value
    }
  }
})

test("compactOwalletError keeps a relayed web page out of the chat", () => {
  const page = [
    "<!DOCTYPE html>",
    '<html lang="en">',
    "  <head>",
    "    <title>Blocked</title>",
    `    <style>@font-face { src: url("data:font/woff2;base64,${"A".repeat(200_000)}") }</style>`,
    "  </head>",
    '  <body><h1 class="type-heading-04">403 - Forbidden</h1></body>',
    "</html>",
  ].join("\n")
  const compact = Norm.compactOwalletError(`\n\n[owallet error] HTTP 403: ${page}`)

  expect(compact).toBe(
    '\n\n[owallet error] HTTP 403: the server answered with a web page instead of a reply ("403 - Forbidden"). The request was blocked before it reached Overpay. Sending the same conversation again is likely to be blocked again.',
  )
  // Still recognised as an owallet error, and what the model said first is kept.
  expect(Norm.isOwalletErrorText(compact)).toBe(true)
  expect(Norm.compactOwalletError(`Half a reply.\n\n[owallet error] HTTP 502: ${page}`)).toBe(
    'Half a reply.\n\n[owallet error] HTTP 502: the server answered with a web page instead of a reply ("403 - Forbidden").',
  )
  // A page with no heading falls back to its title, then to nothing.
  expect(Norm.compactOwalletError("[owallet error] HTTP 503: <html><title>Service Unavailable</title></html>")).toBe(
    '[owallet error] HTTP 503: the server answered with a web page instead of a reply ("Service Unavailable").',
  )
  expect(Norm.compactOwalletError("[owallet error] <html><body>oops</body></html>")).toBe(
    "[owallet error] the server answered with a web page instead of a reply.",
  )
})

test("compactOwalletError leaves ordinary errors and ordinary replies alone", () => {
  const error = '\n\n[owallet error] HTTP 422: {"error":"No available credits for this seller"}'
  expect(Norm.compactOwalletError(error)).toBe(error)
  // A reply that merely contains HTML is not an owallet error.
  const reply = "Here is the page:\n<!DOCTYPE html><html><body>hi</body></html>"
  expect(Norm.compactOwalletError(reply)).toBe(reply)

  const long = `[owallet error] ${"x".repeat(5000)}`
  const cut = Norm.compactOwalletError(long)
  expect(cut).toBe(`[owallet error] ${"x".repeat(1999)}… (3001 more characters)`)
})

test("harnessNote does not replay a relayed web page to the model", () => {
  const note = Norm.harnessNote(`[owallet error] HTTP 403: <!DOCTYPE html><html><h1>403 - Forbidden</h1>${"x".repeat(100_000)}</html>`)
  expect(note.length).toBeLessThan(1000)
  expect(note).toContain('HTTP 403: the server answered with a web page instead of a reply ("403 - Forbidden").')
})

// A fake owallet: `--version` prints the version in `version`, `serve` runs a
// real server on the requested port whose /health reports that version, the
// Overpay it was started for, its own pid (so a test can tell a reused serve
// from a restarted one) and the arguments it got. `serve --help` lists
// `--idle-timeout` only when `idleFlag` is set, like owallet before and after it.
// A bun script run through its shebang, so the serve's command line holds
// "<bin> serve --port N", as a real owallet's does.
async function fakeOwallet(root: string, idleFlag = false) {
  const bin = path.join(root, "bin", "owallet")
  const version = path.join(root, "version")
  await fs.mkdir(root, { recursive: true })
  await fs.writeFile(version, "0.1.10")
  await fs.mkdir(path.dirname(bin), { recursive: true })
  await fs.writeFile(
    bin,
    `#!${process.execPath}
const args = process.argv.slice(2)
const version = (await Bun.file(${JSON.stringify(version)}).text()).trim()
if (args.includes("--version")) console.log("owallet " + version)
else if (args.includes("--help")) {
  console.log("Usage: owallet serve [OPTIONS]")
  ${idleFlag ? 'console.log("      --idle-timeout <DURATION>")' : ""}
} else if (args[0] === "serve") {
  await Bun.write(${JSON.stringify(path.join(root, "starts"))}, (await Bun.file(${JSON.stringify(path.join(root, "starts"))}).text().catch(() => "")) + process.pid + "\\n")
  const port = Number(args[args.indexOf("--port") + 1])
  // Like owallet: the Overpay comes from OVERPAY_RAILS_URL_PROD, which norm sets.
  const overpay_url = process.env.OVERPAY_RAILS_URL_PROD
  Bun.serve({ port, hostname: "127.0.0.1", fetch: () => Response.json({ name: "owallet", version, overpay_url, pid: process.pid, args }) })
}
`,
    { mode: 0o755 },
  )
  await fs.mkdir(path.join(root, "owallet"), { recursive: true })
  await fs.writeFile(path.join(root, "owallet", "owallet.db"), "")
  return { bin, version, starts: path.join(root, "starts") }
}

const health = async (base: string): Promise<{ version: string; pid: number; args: string[] }> =>
  (await fetch(`${base}/health`)).json()

test("a running serve is replaced when the binary on disk is newer, same version or not", async () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const base = Norm.owalletUrl()
  // The port derives from the sandbox path; never touch a serve someone else runs there.
  if (await Norm.probe(base)) return
  const originalPassword = process.env.OWALLET_PASSWORD
  process.env.OWALLET_PASSWORD = "pw"
  // The stale check finds the serve's process with lsof and ps.
  const tools = ["lsof", "ps"].flatMap((tool) => Bun.which(tool, { PATH: originalPath }) ?? [])
  if (tools.length < 2) return
  process.env.PATH = [process.env.PATH, ...tools.map((tool) => path.dirname(tool))].join(path.delimiter)
  const fake = await fakeOwallet(process.env.NORMAN_HOME)
  const pids: number[] = []
  try {
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const first = await health(base)
    pids.push(first.pid)

    // Nothing changed on disk: the running serve is reused.
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    expect((await health(base)).pid).toBe(first.pid)

    // Rebuilt without a version bump: the binary's mtime gives it away.
    const later = new Date(Date.now() + 10_000)
    await fs.utimes(fake.bin, later, later)
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const second = await health(base)
    pids.push(second.pid)
    expect(second.pid).not.toBe(first.pid)
    expect(second.version).toBe("0.1.10")

    // A newer version replaces it too, mtime or not.
    await fs.writeFile(fake.version, "0.1.11")
    const earlier = new Date(Date.now() - 60_000)
    await fs.utimes(fake.bin, earlier, earlier)
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const third = await health(base)
    pids.push(third.pid)
    expect(third.pid).not.toBe(second.pid)
    expect(third.version).toBe("0.1.11")
  } finally {
    for (const pid of pids) {
      try {
        process.kill(pid, "SIGTERM")
      } catch {}
    }
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
}, 30_000)

test("startedByNorman recognises Norman's own serve command and nothing else", () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const bin = path.join(home, "bin", "owallet")
  const bundled = Norm.bundledOwalletPath()
  expect(Norm.startedByNorman(`${bin} serve --port 8765`, bin, "8765")).toBe(true)
  expect(Norm.startedByNorman(`${bin} serve --port 8765 --idle-timeout 30m --loopback-login`, bin, "8765")).toBe(true)
  // The bundled copy, which older Normans ran, counts too.
  expect(Norm.startedByNorman(`${bundled} serve --port 8765`, bin, "8765")).toBe(true)
  // A script behind its interpreter.
  expect(Norm.startedByNorman(`/usr/bin/env bun ${bin} serve --port 8765`, bin, "8765")).toBe(true)
  // Typed by hand, another port, flags of its own, another binary, unreadable.
  expect(Norm.startedByNorman("owallet serve --port 8765", bin, "8765")).toBe(false)
  expect(Norm.startedByNorman(`${bin} serve --port 9000`, bin, "8765")).toBe(false)
  expect(Norm.startedByNorman(`${bin} serve --port 8765 --prod`, bin, "8765")).toBe(false)
  expect(Norm.startedByNorman(`${bin} serve --port 8765 --idle-timeout`, bin, "8765")).toBe(false)
  expect(Norm.startedByNorman(`/opt/other/owallet serve --port 8765`, bin, "8765")).toBe(false)
  expect(Norm.startedByNorman(undefined, bin, "8765")).toBe(false)
})

/** Start the fake's serve the way a person would: in a terminal, with flags of their own. */
function startByHand(bin: string, port: string) {
  const child = Bun.spawn([bin, "serve", "--port", port, "--verbose"], { stdout: "ignore", stderr: "ignore" })
  return child
}

test("a stale serve Norman didn't start is left alone, with a notice", async () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const base = Norm.owalletUrl()
  if (await Norm.probe(base)) return
  const originalPassword = process.env.OWALLET_PASSWORD
  process.env.OWALLET_PASSWORD = "pw"
  const tools = ["lsof", "ps"].flatMap((tool) => Bun.which(tool, { PATH: originalPath }) ?? [])
  if (tools.length < 2) return
  process.env.PATH = [process.env.PATH, ...tools.map((tool) => path.dirname(tool))].join(path.delimiter)
  const fake = await fakeOwallet(process.env.NORMAN_HOME)
  const pids: number[] = []
  Norm.takeLaunchNotices()
  try {
    const child = startByHand(fake.bin, new URL(base).port)
    pids.push(child.pid)
    for (let i = 0; i < 100 && !(await Norm.probe(base, 200)); i++) await Bun.sleep(50)
    // A newer binary on disk would make Norman replace its own serve; not this one.
    await fs.writeFile(fake.version, "0.1.12")
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    expect((await health(base)).pid).toBe(child.pid)
    const notices = Norm.takeLaunchNotices()
    expect(notices).toHaveLength(1)
    expect(notices[0]).toContain("Norman didn't start it")
    expect(notices[0]).toContain("owallet 0.1.12 is installed")
    expect(Norm.takeLaunchNotices()).toEqual([])

    // Older than Norman needs as well: one notice, the version one.
    await Norm.startServer(base)
    await Norm.checkOwalletVersion(base)
    const both = Norm.takeLaunchNotices()
    expect(both).toHaveLength(1)
    expect(both[0]).toContain(`older than Norman needs (${Norm.MIN_OWALLET_VERSION})`)
    expect(both[0]).toContain("stop the running one and Norman will start 0.1.12")
  } finally {
    for (const pid of pids) {
      try {
        process.kill(pid, "SIGTERM")
      } catch {}
    }
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
}, 30_000)

test("the too-old notice says what that owallet version really gets wrong", () => {
  expect(Norm.owalletTooOldReason(undefined)).toContain("limits aren't enforced")
  expect(Norm.owalletTooOldReason([0, 1, 10])).toContain("limits aren't enforced")
  expect(Norm.owalletTooOldReason([0, 1, 11])).toContain("saved copy")
  expect(Norm.owalletTooOldReason([0, 1, 11])).not.toContain("limits")
})

test("an owallet older than Norman needs is named, with how to update it", async () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const base = Norm.owalletUrl()
  if (await Norm.probe(base)) return
  const originalPassword = process.env.OWALLET_PASSWORD
  process.env.OWALLET_PASSWORD = "pw"
  const fake = await fakeOwallet(process.env.NORMAN_HOME)
  const pids: number[] = []
  Norm.takeLaunchNotices()
  try {
    // Not running: nothing to say yet.
    await Norm.checkOwalletVersion(base)
    expect(Norm.takeLaunchNotices()).toEqual([])

    expect(await Norm.startServer(base)).toEqual({ ok: true })
    pids.push((await health(base)).pid)
    await Norm.checkOwalletVersion(base)
    const notices = Norm.takeLaunchNotices()
    expect(notices).toHaveLength(1)
    expect(notices[0]).toContain(`owallet 0.1.10 is older than Norman needs (${Norm.MIN_OWALLET_VERSION})`)
    expect(notices[0]).toContain("limits aren't enforced")
    // The sandbox's own bin/owallet is the bundled one.
    expect(notices[0]).toContain("norman upgrade")

    // Up to date: quiet.
    process.kill(pids[0], "SIGTERM")
    for (let i = 0; i < 40 && (await Norm.probe(base, 200)); i++) await Bun.sleep(50)
    await fs.writeFile(fake.version, Norm.MIN_OWALLET_VERSION)
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    pids.push((await health(base)).pid)
    await Norm.checkOwalletVersion(base)
    expect(Norm.takeLaunchNotices()).toEqual([])
  } finally {
    for (const pid of pids) {
      try {
        process.kill(pid, "SIGTERM")
      } catch {}
    }
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
}, 30_000)

test("Normans launched together start one serve between them", async () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const base = Norm.owalletUrl()
  if (await Norm.probe(base)) return
  const originalPassword = process.env.OWALLET_PASSWORD
  process.env.OWALLET_PASSWORD = "pw"
  const fake = await fakeOwallet(process.env.NORMAN_HOME)
  let pid: number | undefined
  try {
    const results = await Promise.all([1, 2, 3].map(() => Norm.startServerLocked(base)))
    expect(results).toEqual([{ ok: true }, { ok: true }, { ok: true }])
    pid = (await health(base)).pid
    const starts = (await fs.readFile(fake.starts, "utf8")).trim().split("\n")
    expect(starts).toEqual([String(pid)])
  } finally {
    if (pid) {
      try {
        process.kill(pid, "SIGTERM")
      } catch {}
    }
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
  }
}, 30_000)

test("loopbackLogin is on unless turned off", () => {
  const original = process.env.NORMAN_OWALLET_LOOPBACK_LOGIN
  try {
    delete process.env.NORMAN_OWALLET_LOOPBACK_LOGIN
    expect(Norm.loopbackLogin()).toBe(true)
    for (const off of ["0", "off", "false", "no", " OFF "]) {
      process.env.NORMAN_OWALLET_LOOPBACK_LOGIN = off
      expect(Norm.loopbackLogin()).toBe(false)
    }
    process.env.NORMAN_OWALLET_LOOPBACK_LOGIN = "1"
    expect(Norm.loopbackLogin()).toBe(true)
  } finally {
    if (original === undefined) delete process.env.NORMAN_OWALLET_LOOPBACK_LOGIN
    else process.env.NORMAN_OWALLET_LOOPBACK_LOGIN = original
  }
})

test("idleTimeout is off by default and can be turned on", () => {
  const original = process.env.NORMAN_OWALLET_IDLE_TIMEOUT
  try {
    delete process.env.NORMAN_OWALLET_IDLE_TIMEOUT
    expect(Norm.idleTimeout()).toBeUndefined()
    process.env.NORMAN_OWALLET_IDLE_TIMEOUT = "2h"
    expect(Norm.idleTimeout()).toBe("2h")
    for (const off of ["0", "0m", "off"]) {
      process.env.NORMAN_OWALLET_IDLE_TIMEOUT = off
      expect(Norm.idleTimeout()).toBeUndefined()
    }
  } finally {
    if (original === undefined) delete process.env.NORMAN_OWALLET_IDLE_TIMEOUT
    else process.env.NORMAN_OWALLET_IDLE_TIMEOUT = original
  }
})

test("a serve norm starts gets --idle-timeout only from a binary that knows it", async () => {
  process.env.NORMAN_HOME = path.join(home, "sandbox")
  const base = Norm.owalletUrl()
  if (await Norm.probe(base)) return
  const originalPassword = process.env.OWALLET_PASSWORD
  const originalIdle = process.env.NORMAN_OWALLET_IDLE_TIMEOUT
  process.env.OWALLET_PASSWORD = "pw"
  delete process.env.NORMAN_OWALLET_IDLE_TIMEOUT
  const pids: number[] = []
  try {
    // An older owallet: no flag, or it would refuse to start.
    const old = await fakeOwallet(process.env.NORMAN_HOME)
    expect(await Norm.serveTakesIdleTimeout(old.bin)).toBe(false)
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const first = await health(base)
    pids.push(first.pid)
    expect(first.args).not.toContain("--idle-timeout")
    process.kill(first.pid, "SIGTERM")
    for (let i = 0; i < 40 && (await Norm.probe(base, 200)); i++) await Bun.sleep(50)

    // A current one, with the lock off (the default): still no flag.
    const current = await fakeOwallet(process.env.NORMAN_HOME, true)
    expect(await Norm.serveTakesIdleTimeout(current.bin)).toBe(true)
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const second = await health(base)
    pids.push(second.pid)
    expect(second.args).not.toContain("--idle-timeout")
    process.kill(second.pid, "SIGTERM")
    for (let i = 0; i < 40 && (await Norm.probe(base, 200)); i++) await Bun.sleep(50)

    // Turned on: the flag carries the duration.
    process.env.NORMAN_OWALLET_IDLE_TIMEOUT = "30m"
    expect(await Norm.startServer(base)).toEqual({ ok: true })
    const third = await health(base)
    pids.push(third.pid)
    const at = third.args.indexOf("--idle-timeout")
    expect(at).toBeGreaterThan(-1)
    expect(third.args[at + 1]).toBe("30m")
    // The fake knows no --loopback-login, so it is never passed.
    expect(third.args).not.toContain("--loopback-login")
  } finally {
    for (const pid of pids) {
      try {
        process.kill(pid, "SIGTERM")
      } catch {}
    }
    if (originalPassword === undefined) delete process.env.OWALLET_PASSWORD
    else process.env.OWALLET_PASSWORD = originalPassword
    if (originalIdle === undefined) delete process.env.NORMAN_OWALLET_IDLE_TIMEOUT
    else process.env.NORMAN_OWALLET_IDLE_TIMEOUT = originalIdle
  }
}, 30_000)

test("OVERPAY_URL picks the Overpay and the serve's port", () => {
  // overpay.com, by default or by name, keeps owallet's 8765.
  expect(Norm.overpayUrl()).toBe("https://overpay.com")
  expect(Norm.owalletUrl()).toBe("http://127.0.0.1:8765")
  process.env.OVERPAY_URL = "https://overpay.com/"
  expect(Norm.owalletUrl()).toBe("http://127.0.0.1:8765")

  // Any other host gets a port of its own, the same on every launch, and
  // different hosts land apart.
  process.env.OVERPAY_URL = "https://staging.example/"
  expect(Norm.overpayUrl()).toBe("https://staging.example")
  const staging = Norm.owalletUrl()
  const port = Number(new URL(staging).port)
  expect(port).toBeGreaterThanOrEqual(9800)
  expect(port).toBeLessThan(10800)
  expect(Norm.owalletUrl()).toBe(staging)
  process.env.OVERPAY_URL = "http://localhost:3001"
  expect(Norm.owalletUrl()).not.toBe(staging)

  // NORMAN_OWALLET_URL still pins it.
  process.env.NORMAN_OWALLET_URL = "http://127.0.0.1:9999/"
  expect(Norm.owalletUrl()).toBe("http://127.0.0.1:9999")
})

test("without OVERPAY_URL norm follows the URL a flagless owallet would read", () => {
  process.env.OVERPAY_RAILS_URL = "https://plain.example"
  expect(Norm.overpayUrl()).toBe("https://plain.example")
  process.env.OVERPAY_RAILS_URL_PROD = "https://prod-suffixed.example"
  expect(Norm.overpayUrl()).toBe("https://prod-suffixed.example")
  process.env.OVERPAY_URL = "https://explicit.example"
  expect(Norm.overpayUrl()).toBe("https://explicit.example")
})

test("the old NORMAN_OWALLET_ENV still chooses, but staging needs its URL", () => {
  process.env.NORMAN_OWALLET_ENV = "dev"
  expect(Norm.overpayUrl()).toBe("http://localhost:3001")
  process.env.NORMAN_OWALLET_ENV = "staging"
  expect(Norm.overpayUrl()).toBeUndefined()
  process.env.OVERPAY_RAILS_URL_STAGING = "https://staging.example"
  expect(Norm.overpayUrl()).toBe("https://staging.example")
  expect(Norm.owalletUrl()).toBe(`http://127.0.0.1:${NormOwalletUrl.hashedPort("staging.example")}`)
})

test("owallet children get the URL a flagless owallet reads, never a --staging flag", () => {
  process.env.OVERPAY_URL = "https://staging.example"
  const env = NormOwalletUrl.childEnv({ PATH: "/bin" })
  // owallet's built-in prod config replaces the plain variable with the
  // _PROD one at startup, so both are set.
  expect(env.OVERPAY_RAILS_URL_PROD).toBe("https://staging.example")
  expect(env.OVERPAY_RAILS_URL).toBe("https://staging.example")
  expect(env.PATH).toBe("/bin")
  expect(NormOwalletUrl.cliPrefix()).toBe("OVERPAY_RAILS_URL_PROD=https://staging.example ")
  delete process.env.OVERPAY_URL
  expect(NormOwalletUrl.cliPrefix()).toBe("")
})

function fakeHealth(port: number, body: unknown) {
  return Bun.serve({
    port,
    hostname: "127.0.0.1",
    fetch: (req) =>
      new URL(req.url).pathname === "/health" ? Response.json(body) : new Response("not found", { status: 404 }),
  })
}

test("a serve is only reused when it reports the same Overpay", async () => {
  process.env.OVERPAY_URL = "https://staging.example"
  const base = Norm.owalletUrl()
  const port = Number(new URL(base).port)
  const other = fakeHealth(port, { name: "owallet", version: "9.9.9", overpay_url: "https://overpay.com" })
  try {
    expect(await Norm.serveIdentity(base, "https://staging.example")).toBe("mismatch")
    expect(await Norm.serveIdentity(base, "https://overpay.com")).toBe("match")
    // Without relocating (a restart under a running norm) it refuses outright.
    expect(await Norm.startServer(base)).toEqual({ ok: false, reason: "wrong-overpay" })
  } finally {
    other.stop(true)
  }

  const foreign = fakeHealth(port, { hello: "world" })
  try {
    expect(await Norm.serveIdentity(base, "https://staging.example")).toBe("foreign")
  } finally {
    foreign.stop(true)
  }

  // An owallet too old to say which Overpay it serves is reused as before.
  const old = fakeHealth(port, { name: "owallet", version: "0.0.1" })
  try {
    expect(await Norm.serveIdentity(base, "https://staging.example")).toBe("unknown")
  } finally {
    old.stop(true)
  }
})

test("at launch a taken port moves the host to the next free one, recorded for later launches", async () => {
  process.env.OVERPAY_URL = "https://staging.example"
  const host = NormOwalletUrl.hostKey("https://staging.example")
  const base = Norm.owalletUrl()
  const port = Number(new URL(base).port)
  const squatter = fakeHealth(port, { name: "owallet", version: "9.9.9", overpay_url: "https://overpay.com" })
  try {
    // No owallet binary here, so the start itself fails, but only after the move.
    const result = await Norm.startServer(base, { relocate: true })
    expect(result).toEqual({ ok: false, reason: "no-binary" })
    const moved = NormOwalletUrl.recordedPort(host)
    expect(moved).toBeDefined()
    expect(moved).not.toBe(port)
    expect(Norm.owalletUrl()).toBe(`http://127.0.0.1:${moved}`)

  } finally {
    squatter.stop(true)
  }
  // Recording the hashed port again clears the record.
  NormOwalletUrl.recordPort(host, port)
  expect(NormOwalletUrl.recordedPort(host)).toBeUndefined()
})

test("repointDefaults moves seeded URLs to a relocated port and leaves the user's alone", () => {
  process.env.OVERPAY_URL = "https://staging.example"
  const host = NormOwalletUrl.hostKey("https://staging.example")
  const before = Norm.owalletUrl()
  const config: any = Norm.defaults()
  config.mcp.custom = { type: "remote", url: `${before}/mcp` }
  NormOwalletUrl.recordPort(host, NormOwalletUrl.hashedPort(host) === 10799 ? 9800 : NormOwalletUrl.hashedPort(host) + 1)
  const after = Norm.owalletUrl()
  expect(after).not.toBe(before)
  Norm.repointDefaults(config)
  expect(config.provider.overpay.options.baseURL).toBe(`${after}/v1`)
  expect(config.mcp.owallet.url).toBe(`${after}/mcp`)
  expect(config.mcp.custom.url).toBe(`${before}/mcp`)
})

test("a build with OVERPAY_URL switching off always uses overpay.com", () => {
  const g = globalThis as { NORMAN_OVERPAY_URL_ENABLED?: boolean }
  process.env.OVERPAY_URL = "https://staging.example"
  process.env.OVERPAY_RAILS_URL_PROD = "https://other.example"
  try {
    g.NORMAN_OVERPAY_URL_ENABLED = false
    expect(NormOwalletUrl.switchingEnabled()).toBe(false)
    expect(Norm.overpayUrl()).toBe("https://overpay.com")
    expect(Norm.owalletUrl()).toBe("http://127.0.0.1:8765")
    // The child is told overpay.com outright, so an exported variable can't steer it either.
    expect(NormOwalletUrl.childEnv({}).OVERPAY_RAILS_URL_PROD).toBe("https://overpay.com")
    expect(NormOwalletUrl.cliPrefix()).toBe("")
    g.NORMAN_OVERPAY_URL_ENABLED = true
    expect(Norm.overpayUrl()).toBe("https://staging.example")
  } finally {
    delete g.NORMAN_OVERPAY_URL_ENABLED
  }
  // Running from source (no build define), switching is on.
  expect(NormOwalletUrl.switchingEnabled()).toBe(true)
})

// norm's own versions are not on npm, so `.norman/` dirs get the upstream
// @opencode-ai/plugin norm is synced to. An opencode sync bumps packages/plugin;
// this fails until Norm.PLUGIN_VERSION follows.
test("PLUGIN_VERSION matches packages/plugin", async () => {
  const pkg = await Bun.file(path.join(import.meta.dir, "../../../plugin/package.json")).json()
  expect(Norm.PLUGIN_VERSION).toBe(pkg.version)
})
