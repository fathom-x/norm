export * as Norm from "./norm"

import path from "path"
import os from "os"
import fs from "fs/promises"
import { existsSync, mkdirSync } from "fs"
import { spawn, execFile } from "child_process"
import { randomBytes } from "crypto"
import { Global } from "@opencode-ai/core/global"
import { NormBudget } from "@opencode-ai/core/norm-budget"
import { NormPricing } from "@opencode-ai/core/norm-pricing"
import { NormAgentModels } from "@opencode-ai/core/norm-agent-models"
import { NormOwalletUrl } from "@opencode-ai/core/norm-owallet-url"
import { Flock } from "@opencode-ai/core/util/flock"
import { WalletKeychain } from "./keychain"
import type { ConfigV1 } from "@opencode-ai/core/v1/config/config"

// norm is opencode preconfigured for the Overpay owallet-marketplace stack:
// it ships with the `overpay` provider (owallet's `/v1` OpenAI-compatible
// endpoint) and the `owallet` MCP server wired in by default, and on startup
// it will bring up `owallet serve` and mint a provider key when it can do so
// non-interactively. Everything here is a *default*: any user or project
// config merges over it, and NORMAN_DISABLE=1 turns the whole layer off.
//
// NORMAN_HOME=/tmp/example relocates everything norm owns — state, wallet DB,
// binaries, serve port — under one throwaway directory (see `normHome`).

export const PROVIDER_ID = "overpay"

/**
 * The `@opencode-ai/plugin` version installed into each `.opencode/` config
 * directory, so a project's own tools and plugins can import it. Upstream
 * installs the release's own version, but norm's versions (0.1.x) were never
 * published to npm: the install failed, the import of every project tool
 * failed with it, and every prompt in such a project answered "Unexpected
 * server error". This is the upstream release norm is synced to, the version
 * of `packages/plugin` (a test keeps the two equal; bump it on each sync).
 */
export const PLUGIN_VERSION = "1.18.18"
export const MCP_NAME = "owallet"
/** opencode names an MCP server's tools `<server>_<tool>`. */
export const MCP_TOOL_PREFIX = `${MCP_NAME}_`
/** tools/call request `_meta` key owallet (>= 0.1.11) reads a spend limit (USD) from. */
export const MCP_SPEND_LIMIT_META = "owallet/spend_limit_usd"

/**
 * What an owallet MCP call spent, in cents: owallet (>= 0.1.11) reports a
 * purchase's settled charge as `_meta["owallet/spent_cents"]` on the
 * tools/call result. `undefined` when the result carries none.
 */
export function mcpSpentCents(result: unknown): number | undefined {
  if (!result || typeof result !== "object") return
  const meta = (result as { _meta?: unknown })._meta
  if (!meta || typeof meta !== "object") return
  const cents = (meta as Record<string, unknown>)["owallet/spent_cents"]
  if (typeof cents !== "number" || !Number.isFinite(cents) || cents < 0) return
  return cents
}

/** `NORMAN_DISABLE=1` (or "true") switches off config defaults and bootstrap. */
export function disabled() {
  const flag = process.env.NORMAN_DISABLE
  return flag === "1" || flag === "true"
}

/**
 * The Overpay norm talks to (`OVERPAY_URL`, default overpay.com), or
 * undefined for a legacy `NORMAN_OWALLET_ENV=staging` with no URL. See
 * `@opencode-ai/core/norm-owallet-url`, shared with the TUI.
 */
export const overpayUrl = NormOwalletUrl.overpayUrl

/**
 * `NORMAN_HOME=/tmp/example` — the sandbox root. Everything norm owns moves
 * under it: the XDG dirs (see `@opencode-ai/core/global`), the owallet wallet
 * database and its state/config dirs, the bundled binaries, and the port the
 * auto-started `owallet serve` listens on. It exists so a fresh install can be
 * exercised end to end — first-run prompts, wallet setup, key mint and all —
 * without touching the real ~/.owallet, ~/.norm or XDG dirs. Returns an
 * absolute path (owallet children may run from another cwd), or undefined
 * when unset.
 */
export const normHome = NormOwalletUrl.normHome

/** Where a sandbox keeps owallet's DB, per-wallet state and `*.owallet` config. */
function sandboxOwalletDir(root: string) {
  return path.join(root, "owallet")
}

// One warning per process for ambient overrides the sandbox refuses.
let sandboxOverrideWarned = false

/**
 * Point owallet's own env vars at the sandbox, so every owallet norm runs —
 * the auto-started `serve`, first-run `init`/`generate`, `authorize`,
 * `provider-key create` — reads and writes inside `NORMAN_HOME`.
 *
 * The sandbox is ABSOLUTE: an `OWALLET_HOME`/`OWALLET_DB_PATH`/
 * `OWALLET_CONFIG_DIR` pointing outside the root is overridden (an inside
 * path is kept — it is already sandbox-consistent). Earlier setdefault
 * semantics let a leftover export from previous experiments silently point
 * a "sandboxed" norm at the real wallet — observed in the field with a
 * stale `NORMAN_OWALLET_URL`, which `owalletUrl` now likewise ignores under
 * a sandbox. Refused overrides are named once on stderr; unset NORMAN_HOME
 * to use them. No-op without a sandbox; called from every entry point that
 * may spawn owallet.
 */
export function applySandboxEnv(): void {
  const root = normHome()
  if (!root) return
  const dir = sandboxOwalletDir(root)
  // `owallet init` creates the DB's parent itself, but the `*.owallet` config
  // scaffolding it writes alongside does not.
  try {
    mkdirSync(dir, { recursive: true })
  } catch {}
  const inside = (value: string) => {
    const resolved = path.resolve(value)
    return resolved === root || resolved.startsWith(root + path.sep)
  }
  const sandboxValues: Record<string, string> = {
    OWALLET_HOME: dir,
    OWALLET_DB_PATH: path.join(dir, "owallet.db"),
    OWALLET_CONFIG_DIR: dir,
  }
  const refused: string[] = []
  for (const [key, value] of Object.entries(sandboxValues)) {
    const current = process.env[key]
    if (current && inside(current)) continue
    if (current) refused.push(`${key}=${current}`)
    process.env[key] = value
  }
  if (process.env.NORMAN_OWALLET_URL) refused.push(`NORMAN_OWALLET_URL=${process.env.NORMAN_OWALLET_URL}`)
  if (refused.length && !sandboxOverrideWarned) {
    sandboxOverrideWarned = true
    process.stderr.write(
      `[norman] NORMAN_HOME sandbox ignores ${refused.join(", ")} — the sandbox is fully self-contained; unset NORMAN_HOME to use them.\n`,
    )
  }
}

/**
 * Base URL of the owallet serve: the `NORMAN_HOME` sandbox's own port, else
 * `NORMAN_OWALLET_URL`, else the port for the Overpay host (8765 for
 * overpay.com, a per-host port otherwise). See `NormOwalletUrl.owalletUrl`.
 */
export const owalletUrl = NormOwalletUrl.owalletUrl

/**
 * The norm config layer, merged in at the *lowest* precedence — every other
 * config source (global, project, env) wins over these entries. Shapes match
 * what `owallet install --opencode-global` would write, so the two paths are
 * interchangeable; the `default` model is owallet's catalog-independent
 * sentinel (`GET /v1/models` always offers it first).
 */
// The owallet base `defaults()` last seeded, so `repointDefaults` can tell a
// seeded URL from one the user configured.
let seededBase: string | undefined

export function defaults(): ConfigV1.Info {
  const base = owalletUrl()
  seededBase = base
  return {
    provider: {
      [PROVIDER_ID]: {
        npm: "@ai-sdk/openai-compatible",
        name: "Overpay",
        options: { baseURL: `${base}/v1` },
        models: { default: { name: "Overpay marketplace (default)" } },
      },
    },
    mcp: {
      [MCP_NAME]: { type: "remote", url: `${base}/mcp`, enabled: true },
    },
  } as ConfigV1.Info
}

/**
 * Point the seeded provider and MCP URLs at the current owallet base. The
 * config is loaded before the bootstrap, so when the bootstrap moved this
 * Overpay host to another port (its own port was taken), the seeded URLs
 * still name the old one. URLs the user configured are left alone.
 */
export function repointDefaults(config: { provider?: Record<string, any>; mcp?: Record<string, any> }): void {
  const from = seededBase
  const to = owalletUrl()
  if (!from || from === to) return
  const provider: any = config.provider?.[PROVIDER_ID]
  if (provider?.options?.baseURL === `${from}/v1`) provider.options.baseURL = `${to}/v1`
  const mcp: any = config.mcp?.[MCP_NAME]
  if (mcp?.type === "remote" && mcp.url === `${from}/mcp`) mcp.url = `${to}/mcp`
}

/**
 * norm ships with exactly one AI provider: Overpay. Unlike `defaults()`, this
 * is not a default — it is applied *after* every config source has merged
 * (global, project, env, managed preferences), so no `opencode.json` can add
 * another provider back. Without it the picker also lists every provider
 * opencode knows about — notably OpenCode Zen, which is free and needs no
 * login, so it shows up for every user and routes around the marketplace
 * entirely. `NORMAN_DISABLE=1` turns the whole norm layer off, and this with it.
 */
export function enforceProviders(config: ConfigV1.Info): void {
  config.enabled_providers = [PROVIDER_ID]
  // A leftover `disabled_providers: ["overpay"]` would leave no provider at all.
  if (config.disabled_providers) {
    config.disabled_providers = config.disabled_providers.filter((id) => id !== PROVIDER_ID)
  }
}

// $HOME first (matching the install script and owallet itself), os.homedir()
// as the fallback — the env var also keeps this testable, since bun caches
// os.homedir() at process start.
function homeDir() {
  return process.env.HOME || os.homedir()
}

/**
 * owallet reports a failure that happens mid-stream as ordinary assistant
 * text starting with this marker (its HTTP status is already committed to
 * 200 by then). Callers that treat the reply as data — the session title
 * generator — must not mistake it for content.
 */
export const OWALLET_ERROR_MARKER = "[owallet error]"

export function isOwalletErrorText(text: string): boolean {
  return text.trimStart().startsWith(OWALLET_ERROR_MARKER)
}

/**
 * An owallet refusal or failure as later turns should present it to the
 * model. owallet streams these as reply text, so opencode stores them as
 * an ordinary assistant reply — and replaying that put words in the model's
 * mouth it never said: models disowned the turn or took the error for
 * something the user wrote. MessageV2 drops that text and puts this note
 * on the next user message instead, opencode's usual harness-note shape.
 */
/** owallet's plain-completion header (`x-owallet-tools: none`, after owallet
 * 0.1.10); older serves ignore it and keep attaching their tool roster. */
export const TOOLS_HEADER = "x-owallet-tools"
/** opencode's housekeeping agents: they send no tools and need none. */
export const PLAIN_AGENTS = new Set(["title", "compaction", "summary"])

/** How many of a session's first user messages may each try to title it. */
export const TITLE_ATTEMPTS = 3

/** A reply text split at owallet's error marker: what the model actually
 * said (possibly empty), and the error owallet appended, if any. */
export function splitOwalletError(text: string): { reply: string; error?: string } {
  const at = text.indexOf(OWALLET_ERROR_MARKER)
  if (at === -1) return { reply: text }
  return { reply: text.slice(0, at).trimEnd(), error: text.slice(at) }
}

// An owallet error is one or two sentences. Anything longer is a relayed
// response body, which nobody should have to read in a chat.
const OWALLET_ERROR_MAX = 2000

/**
 * owallet relays an upstream failure's body verbatim, and a firewall or
 * proxy in front of Overpay answers with a whole web page: a 403 once put
 * 221 KB of HTML (inline fonts included) into the chat, and then into every
 * later request of that conversation. This cuts the error down to what a
 * person can act on. Text without owallet's marker is returned untouched.
 */
export function compactOwalletError(text: string): string {
  const at = text.indexOf(OWALLET_ERROR_MARKER)
  if (at === -1) return text
  const head = text.slice(0, at + OWALLET_ERROR_MARKER.length)
  const reason = text.slice(at + OWALLET_ERROR_MARKER.length)
  const html = reason.search(/<!doctype html|<html[\s>]/i)
  if (html === -1) {
    if (reason.length <= OWALLET_ERROR_MAX) return text
    return `${head}${reason.slice(0, OWALLET_ERROR_MAX)}… (${reason.length - OWALLET_ERROR_MAX} more characters)`
  }
  // "HTTP 403:" as owallet prefixed it, then the page's own heading.
  const status = reason.slice(0, html).trim()
  const label = (reason.match(/<h1[^>]*>([^<]{1,120})<\/h1>/i) ?? reason.match(/<title[^>]*>([^<]{1,120})<\/title>/i))?.[1]
    .replace(/\s+/g, " ")
    .trim()
  return [
    head,
    status,
    `the server answered with a web page instead of a reply${label ? ` ("${label}")` : ""}.`,
    ...(/\b403\b/.test(status)
      ? [
          "The request was blocked before it reached Overpay. Sending the same conversation again is likely to be blocked again.",
        ]
      : []),
  ]
    .filter(Boolean)
    .join(" ")
}

export function harnessNote(errorText: string): string {
  const reason = compactOwalletError(errorText.trim()).slice(OWALLET_ERROR_MARKER.length).trim()
  return [
    "<system-reminder>",
    "The previous request in this conversation never got a reply from you: Norman's wallet (owallet) refused or failed it before or while it reached a model. The user saw this message from the harness — neither you nor the user wrote it:",
    reason,
    "</system-reminder>",
  ].join("\n")
}

/** Where owallet keeps its encrypted DB (mirrors `owallet_db::default_db_path`). */
export function owalletDbPath() {
  if (process.env.OWALLET_DB_PATH) return process.env.OWALLET_DB_PATH
  const root = normHome()
  if (root) return path.join(sandboxOwalletDir(root), "owallet.db")
  return path.join(homeDir(), ".owallet", "owallet.db")
}

function owalletBinaryName() {
  return process.platform === "win32" ? "owallet.exe" : "owallet"
}

/**
 * The owallet the installer manages, alongside the norman binary itself: in
 * ~/.norman/bin, or ~/.norm/bin for an install from before the rename that
 * the installer has not moved yet (issue 97).
 */
export function bundledOwalletPath() {
  const root = normHome()
  if (root) return path.join(root, "bin", owalletBinaryName())
  const current = path.join(homeDir(), ".norman", "bin", owalletBinaryName())
  const legacy = path.join(homeDir(), ".norm", "bin", owalletBinaryName())
  return !existsSync(current) && existsSync(legacy) ? legacy : current
}

/** First owallet on PATH that is NOT the bundled one — a pre-existing install. */
export function systemOwalletPath(): string | undefined {
  const bundled = bundledOwalletPath()
  for (const dir of (process.env.PATH ?? "").split(path.delimiter)) {
    if (!dir) continue
    const candidate = path.join(dir, owalletBinaryName())
    if (candidate === bundled) continue
    if (existsSync(candidate)) return candidate
  }
  return undefined
}

export type OwalletChoice = "system" | "bundled"

function choiceFile() {
  return path.join(Global.Path.data, "owallet-binary.json")
}

export async function readOwalletChoice(): Promise<OwalletChoice | undefined> {
  const parsed = await fs
    .readFile(choiceFile(), "utf8")
    .then((text) => JSON.parse(text))
    .catch(() => undefined)
  if (parsed?.choice === "system" || parsed?.choice === "bundled") return parsed.choice
  return undefined
}

export async function recordOwalletChoice(choice: OwalletChoice): Promise<void> {
  await fs.writeFile(choiceFile(), JSON.stringify({ choice }, null, 2) + "\n")
}

/**
 * The owallet binary the bootstrap should use. A recorded first-run choice
 * wins; without one (or when the chosen binary is gone) this falls back to
 * whatever exists, preferring a pre-existing install over the bundled one —
 * least surprising for someone who was already running their own owallet.
 */
export function resolveOwalletBinary(choice?: OwalletChoice): string | undefined {
  const bundled = existsSync(bundledOwalletPath()) ? bundledOwalletPath() : undefined
  const system = systemOwalletPath()
  // A sandbox is deterministic and prompt-free: its own binary if one was
  // installed there, otherwise whatever is on PATH — which is the point of
  // pointing NORMAN_HOME at an empty directory (fresh state, existing binary).
  if (normHome()) return bundled ?? system
  if (choice === "bundled") return bundled ?? system
  if (choice === "system") return system ?? bundled
  return system ?? bundled
}

/**
 * True when the first launch found a pre-existing owallet install and the
 * user hasn't yet said whether norm should use it or its own bundled copy.
 * The bundled binary need not be on disk — the installer deliberately skips
 * it when another owallet exists, and only fetches it once a "bundled"
 * choice is recorded — so requiring it here would make the prompt (and that
 * installer branch) unreachable. With no pre-existing install there is
 * nothing to ask: the bundled copy, when present, is the only option.
 */
export async function needsOwalletChoice(): Promise<boolean> {
  if (disabled()) return false
  // Nothing to decide in a sandbox — `resolveOwalletBinary` picks for it.
  if (normHome()) return false
  if ((await readOwalletChoice()) !== undefined) return false
  return systemOwalletPath() !== undefined
}

/**
 * First-run prompt: an existing owallet was found next to norm's bundled
 * one — ask which the bootstrap should use, and remember the answer. `ask`
 * is injected by the CLI layer (UI.input) so this module stays UI-free.
 * No-op outside a TTY, in a NORMAN_HOME sandbox, or when there is nothing to
 * decide. Either way the wallet database (~/.owallet) is shared — this only
 * picks the server binary norm auto-starts.
 */
export async function firstRunOwalletChoice(ask: (prompt: string) => Promise<string>): Promise<void> {
  applySandboxEnv()
  if (!process.stdin.isTTY || !process.stdout.isTTY) return
  if (!(await needsOwalletChoice())) return
  const system = systemOwalletPath()
  const bundledInstalled = existsSync(bundledOwalletPath())
  // When the bundled copy isn't on disk (the installer leaves an existing
  // owallet alone until told otherwise), default to the existing install —
  // it's the only one that can run right now.
  const fallback: OwalletChoice = bundledInstalled ? "bundled" : "system"
  process.stderr.write(
    [
      "",
      "Found an existing owallet install:",
      `  existing:  ${system}`,
      `  bundled:   ${bundledOwalletPath()}${
        bundledInstalled ? " (version-matched to Norman)" : " (not installed yet)"
      }`,
      `  wallet db: ${owalletDbPath()} — used either way`,
      "",
      "Which owallet should Norman run?",
      `  1) the existing install${fallback === "system" ? " (default)" : ""}`,
      `  2) Norman's bundled owallet${fallback === "bundled" ? " (default)" : ""}`,
      "",
    ].join("\n"),
  )
  const answer = (await ask("Choice [1/2]: ")).trim()
  const choice: OwalletChoice = answer === "1" ? "system" : answer === "2" ? "bundled" : fallback
  await recordOwalletChoice(choice)
  if (choice === "bundled" && !bundledInstalled) {
    process.stderr.write(
      `Recorded — re-run the Norman install one-liner to fetch the bundled owallet;\n` +
        `until then Norman keeps using ${system}. Change later in ${choiceFile()}\n`,
    )
    return
  }
  process.stderr.write(
    `Using ${choice === "system" ? system : bundledOwalletPath()} — change later in ${choiceFile()}\n`,
  )
}

/** Locate the owallet binary honoring the recorded first-run choice. */
async function owalletBinary(): Promise<string | undefined> {
  return resolveOwalletBinary(await readOwalletChoice())
}

/**
 * Environment for a spawned `owallet` command: `env` plus the Overpay URL, so
 * the child talks to the same Overpay as norm. No `--staging`/`--dev` flags:
 * every command is a flagless owallet pointed at the URL.
 */
function owalletChildEnv(env: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  return NormOwalletUrl.childEnv(env)
}

function walletSetupFile() {
  return path.join(Global.Path.data, "owallet-setup.json")
}

/**
 * LEGACY: the password early norm builds used when setting a wallet up by
 * themselves (fathom-x/norm#18). New setups get a random password kept
 * by `storeWalletPassword`, but wallets created back then
 * carry the defaultPassword marker, and `applyAutoSetupPassword` keeps
 * restoring it for them.
 */
export const DEFAULT_OWALLET_PASSWORD = "norm"

async function readWalletSetupState(): Promise<any> {
  return fs
    .readFile(walletSetupFile(), "utf8")
    .then((text) => JSON.parse(text))
    .catch(() => undefined)
}

/** True when the user answered "no" to the first-run wallet setup offer. */
export async function readWalletSetupDeclined(): Promise<boolean> {
  return (await readWalletSetupState())?.declined === true
}

export async function recordWalletSetupDeclined(): Promise<void> {
  await fs.writeFile(walletSetupFile(), JSON.stringify({ declined: true }, null, 2) + "\n")
}

/** True when norm auto-created the wallet DB under the default password. */
export async function readAutoSetupDefaultPassword(): Promise<boolean> {
  return (await readWalletSetupState())?.defaultPassword === true
}

export async function recordAutoSetup(defaultPassword: boolean): Promise<void> {
  await fs.writeFile(
    walletSetupFile(),
    JSON.stringify({ autoSetup: true, defaultPassword }, null, 2) + "\n",
  )
}

/**
 * Overpay-connect state for wallets norm set up. `false` = the wallet was
 * created but `owallet authorize` has not succeeded yet, so the launch
 * sequence keeps re-offering it (connecting is part of getting started —
 * norm is Overpay-preconfigured, and an unlinked wallet can't buy
 * anything). Wallets that predate norm's setup are never marked and never
 * nagged: they were "started" before this rule existed.
 */
export async function readOverpayAuthorized(): Promise<boolean | undefined> {
  const state = await readWalletSetupState()
  return typeof state?.authorized === "boolean" ? state.authorized : undefined
}

export async function recordOverpayAuthorized(authorized: boolean): Promise<void> {
  const state = (await readWalletSetupState()) ?? {}
  await fs.writeFile(
    walletSetupFile(),
    JSON.stringify({ ...state, authorized }, null, 2) + "\n",
  )
}

/**
 * The wallet password Norman keeps for the wallet, so nobody types one
 * (management, 2026-12-18: no password friction, no auto-lock; the wallet
 * only spends credits for now, and an unattended `/loop` must never stall
 * because the wallet locked). Every launch, TTY or not, reads it into
 * `OWALLET_PASSWORD` (`applyAutoSetupPassword`); an exported
 * `OWALLET_PASSWORD` always wins.
 *
 * Where it is kept depends on whose password it is:
 * - A password Norman generated for a new wallet (random, used for nothing
 *   else) goes into the OS keychain (`WalletKeychain`), under the database's
 *   path. Only where there is no keychain (a Linux server without a Secret
 *   Service, a NORMAN_HOME sandbox, `NORMAN_KEYCHAIN=0`) is it written to
 *   this file beside the database instead (mode 0600). Random rather than a
 *   fixed default such as norm#18's "norm": a fixed word is public, so a
 *   copy of the database alone would open.
 * - A password the owner chose (`ensureServePassword`) may be one they use
 *   elsewhere, so it is never written to a file: it is kept in the keychain
 *   only if they say so, else asked for whenever owallet has to be started.
 *
 * A password an older Norman left in the file is moved into the keychain the
 * first time it is read where one works.
 */
export function walletPasswordFile(): string {
  return path.join(path.dirname(owalletDbPath()), "norman-password")
}

/** The keychain entry for this wallet: one per database, so wallets don't share one. */
function keychainName(): string {
  return path.resolve(owalletDbPath())
}

/** A sandbox keeps everything under NORMAN_HOME (`rm -rf` undoes it), so no keychain there. */
function keychainAllowed(): boolean {
  return !normHome()
}

/** Where the password Norman keeps is, for messages: "the macOS Keychain", the file, or nothing. */
export type WalletPasswordStore = "keychain" | "file"

export async function readStoredWalletPassword(
  options: { migrate: boolean } = { migrate: true },
): Promise<string | undefined> {
  if (keychainAllowed()) {
    const kept = await WalletKeychain.get(keychainName())
    if (kept) return kept
  }
  const file = walletPasswordFile()
  const text = await fs.readFile(file, "utf8").catch(() => undefined)
  const password = text?.trim()
  if (!password) return undefined
  // Left by an older Norman: move it out of the plain file where a keychain works.
  if (options.migrate && keychainAllowed() && (await WalletKeychain.set(keychainName(), password))) {
    await fs.rm(file, { force: true }).catch(() => {})
  }
  return password
}

/**
 * Keep the wallet password: in the keychain where one works, else (with
 * `file: true`, for a password Norman generated) in the password file.
 * Returns where it went, or undefined when it was not kept.
 */
export async function storeWalletPassword(
  password: string,
  options: { file: boolean } = { file: true },
): Promise<WalletPasswordStore | undefined> {
  const file = walletPasswordFile()
  if (keychainAllowed() && (await WalletKeychain.set(keychainName(), password))) {
    await fs.rm(file, { force: true }).catch(() => {})
    return "keychain"
  }
  if (!options.file) return undefined
  await fs.mkdir(path.dirname(file), { recursive: true })
  const tmp = `${file}.${process.pid}.tmp`
  await fs.writeFile(tmp, password + "\n", { mode: 0o600 })
  await fs.rename(tmp, file)
  return "file"
}

/** True when `storeWalletPassword` would put it in a keychain rather than a file. */
export async function walletKeychainUsable(): Promise<boolean> {
  return keychainAllowed() && (await WalletKeychain.get(keychainName())) !== undefined
}

/** Where the kept password is, in words: "the macOS Keychain (norman-owallet)" or the file's path. */
async function walletPasswordWhere(): Promise<string | undefined> {
  if (keychainAllowed() && (await WalletKeychain.get(keychainName()))) {
    return `${WalletKeychain.label()} (entry "${WalletKeychain.SERVICE}")`
  }
  if (existsSync(walletPasswordFile())) return walletPasswordFile()
  return undefined
}

/** A new random wallet password (256 bits, base64url). */
export function generateWalletPassword(): string {
  return randomBytes(32).toString("base64url")
}

/**
 * Make the wallet's password available to this process (serve auto-start,
 * provider-key mint, CLI children) when the user hasn't exported their own:
 * the password Norman keeps (keychain or file), else the legacy default of
 * a wallet an early norm set up under "norm".
 */
export async function applyAutoSetupPassword(): Promise<void> {
  if (process.env.OWALLET_PASSWORD) return
  const stored = await readStoredWalletPassword()
  if (stored) {
    process.env.OWALLET_PASSWORD = stored
    return
  }
  if (await readAutoSetupDefaultPassword()) {
    process.env.OWALLET_PASSWORD = DEFAULT_OWALLET_PASSWORD
  }
}

/**
 * The password a new wallet is set up with: an exported OWALLET_PASSWORD,
 * else one kept from an earlier attempt that didn't finish, else a new
 * random one, kept (keychain, else file) before `owallet init` so a
 * database never exists without its password kept somewhere.
 */
async function setupPassword(): Promise<string> {
  if (process.env.OWALLET_PASSWORD) return process.env.OWALLET_PASSWORD
  const stored = await readStoredWalletPassword()
  if (stored) return stored
  const password = generateWalletPassword()
  await storeWalletPassword(password)
  return password
}

/**
 * True when the first-run wallet setup should be offered: the norm layer is
 * on, no wallet database exists yet, an owallet binary is available to
 * create one, and the user hasn't previously declined the offer.
 */
export async function needsWalletSetup(): Promise<boolean> {
  if (disabled()) return false
  if (existsSync(owalletDbPath())) return false
  if (await readWalletSetupDeclined()) return false
  return (await owalletBinary()) !== undefined
}

/** Run an owallet subcommand on the caller's terminal — prompts, seed-phrase output and all. */
function runInteractive(bin: string, args: string[], env: NodeJS.ProcessEnv): Promise<number> {
  return new Promise((resolve) => {
    const child = spawn(bin, args, { stdio: "inherit", env })
    child.on("error", () => resolve(1))
    child.on("exit", (code) => resolve(code ?? 1))
  })
}

/**
 * Run an owallet subcommand with its stdout discarded. Used for the
 * auto-setup's `generate`, whose stdout includes the seed phrase — the
 * phrase is deliberately never displayed (fathom-x/norm#18);
 * `owallet export key --format mnemonic` prints it on demand.
 */
function runQuiet(bin: string, args: string[], env: NodeJS.ProcessEnv): Promise<{ code: number; stderr: string }> {
  return new Promise((resolve) => {
    execFile(bin, args, { env, timeout: 60_000 }, (error: any, _stdout, stderr) => {
      resolve({ code: error ? (typeof error.code === "number" ? error.code : 1) : 0, stderr: stderr ?? "" })
    })
  })
}

/**
 * First-run setup for a bundled owallet, with no password to choose: the
 * wallet is set up under a random password Norman keeps (keychain, else a file)
 * (`setupPassword`; an exported OWALLET_PASSWORD wins), then a wallet is
 * generated automatically.
 * The seed phrase is NOT printed (`generate`'s stdout is discarded); the
 * user backs it up on demand with `owallet export key --format mnemonic`.
 * Connecting to Overpay is mandatory and runs last — the browser OAuth
 * (PKCE) flow that logs into Overpay and links this wallet — after which
 * the bootstrap mints the provider key for this very session.
 */
async function autoWalletSetup(
  bin: string,
  askSecret: (prompt: string) => Promise<string>,
): Promise<void> {
  process.stderr.write(
    [
      "",
      "First run: setting up your owallet wallet.",
      `  database:  ${owalletDbPath()}`,
      "  The seed phrase is not displayed. Back it up anytime with:",
      "    owallet export key --format mnemonic",
      "",
    ].join("\n"),
  )
  const password = await setupPassword()
  // OWALLET_PASSWORD makes `init` non-interactive and unlocks the DB for
  // `generate`; OWALLET_WALLET_PASSWORD short-circuits generate's separate
  // per-wallet (web admin) password prompt with the same password.
  // Both run with stdout discarded — generate's stdout carries the seed
  // phrase.
  const env = {
    ...process.env,
    OWALLET_PASSWORD: password,
    OWALLET_WALLET_PASSWORD: process.env.OWALLET_WALLET_PASSWORD || password,
  }
  for (const step of ["init", "generate"]) {
    const args = [step]
    const result = await runQuiet(bin, args, owalletChildEnv(env))
    if (result.code !== 0) {
      const detail = result.stderr.trim()
      process.stderr.write(
        `\`owallet ${step}\` exited with code ${result.code}${detail ? `:\n${detail}\n` : " — "}` +
          `Norman will retry setup on the next launch.\n`,
      )
      // The TUI takes the screen the moment this returns; without a pause the
      // one explanation of why Overpay is unavailable scrolls past unread.
      // (askSecret because it's the prompt this path has; input is discarded.)
      await askSecret("Press Enter to continue without Overpay: ").catch(() => "")
      return
    }
  }
  await recordAutoSetup(false)
  // The bootstrap that runs next starts `owallet serve` and mints the
  // provider key with it; later launches read the kept password.
  process.env.OWALLET_PASSWORD = password

  // Connecting to Overpay is part of getting started, not an option: norm
  // exists to route through the marketplace, and an unlinked wallet can't
  // buy anything. owallet's sign-in runs now: it prints a link and a code
  // to approve from any device (no localhost redirect, so it works over SSH
  // and in containers); a failed or abandoned attempt is retried on every launch until it succeeds
  // (`ensureOverpayConnected`).
  process.stderr.write(
    "\nWallet ready. Connecting to Overpay — this links the wallet to your\n" +
      "Overpay account. Open the link below on any device, sign in and choose\n" +
      "Allow; Norman's provider key is minted automatically afterwards.\n\n",
  )
  const code = await runInteractive(bin, ["authorize"], owalletChildEnv(env))
  await recordOverpayAuthorized(code === 0)
  process.stderr.write(
    code === 0
      ? "Connected to Overpay.\n"
      : "Overpay connect didn't complete — Norman will retry on the next launch\n" +
          "(or run `owallet authorize` yourself).\n",
  )
  process.stderr.write(await dashboardPasswordNote(password))
}

/** Where the wallet dashboard's password is, when Norman made it up. */
async function dashboardPasswordNote(password: string): Promise<string> {
  const where = await walletPasswordWhere()
  if (!where || (await readStoredWalletPassword()) !== password) return ""
  return (
    `\nThe wallet dashboard (${owalletUrl()}/wallet) opens without a password on\n` +
    `this machine; if it ever asks, the password is in ${where}.\n`
  )
}

/**
 * First-run wallet setup: an owallet binary is present but there is no
 * wallet database, so the bootstrap could neither start `owallet serve` nor
 * mint a provider key — a fresh install would sit at "cannot connect" with
 * no hint. Runs before the TUI owns the terminal.
 *
 * A bundled owallet gets the zero-question path (`autoWalletSetup` above).
 * A pre-existing (system) owallet keeps the offer below (Y/n, and the seed
 * phrase is shown), but no password is asked for either: it gets the same
 * random password Norman keeps (keychain, else a file), handed to the child commands
 * and kept in this process's env so the bootstrap that runs moments later
 * can auto-start the server and mint the overpay key for this very session.
 * `ask`/`askSecret` are injected by the CLI layer (UI.input /
 * UI.inputSecret) so this module stays UI-free. A decline is recorded and
 * not asked again; an aborted or failed setup is re-offered on the next
 * launch.
 */
export async function firstRunWalletSetup(
  ask: (prompt: string) => Promise<string>,
  askSecret: (prompt: string) => Promise<string>,
): Promise<void> {
  applySandboxEnv()
  if (!process.stdin.isTTY || !process.stdout.isTTY) return
  if (!(await needsWalletSetup())) return
  const bin = (await owalletBinary())!
  // Inside a NORMAN_HOME sandbox every wallet is throwaway and the binary is
  // picked without prompting, so the zero-question path applies even when the
  // binary came from PATH rather than <NORMAN_HOME>/bin. Without this, pointing
  // NORMAN_HOME at an empty directory silently exercises the *interactive*
  // first-run instead of the one real users get — a sandbox that quietly
  // tests the wrong code path is worse than no sandbox.
  if (bin === bundledOwalletPath() || normHome()) return autoWalletSetup(bin, askSecret)
  process.stderr.write(
    [
      "",
      "Norman routes the overpay provider through a local owallet server, but",
      `there is no wallet database yet (${owalletDbPath()}).`,
      "",
      "Setting one up runs `owallet init` and `owallet generate` (mint a seed",
      "phrase — write it down).",
      "",
    ].join("\n"),
  )
  const answer = (await ask("Set up the wallet now? [Y/n]: ")).trim().toLowerCase()
  if (answer === "n" || answer === "no") {
    await recordWalletSetupDeclined()
    process.stderr.write(
      `Skipping — run \`owallet init\` and \`owallet generate\` yourself when ready.\n` +
        `(Delete ${walletSetupFile()} to see this offer again.)\n`,
    )
    return
  }

  const password = await setupPassword()

  // OWALLET_PASSWORD makes `init` non-interactive and unlocks the DB for
  // `generate`; OWALLET_WALLET_PASSWORD answers generate's per-wallet (web
  // admin) password prompt. generate prints the seed phrase on the
  // inherited terminal.
  const env = {
    ...process.env,
    OWALLET_PASSWORD: password,
    OWALLET_WALLET_PASSWORD: process.env.OWALLET_WALLET_PASSWORD || password,
  }
  for (const step of ["init", "generate"]) {
    const args = [step]
    process.stderr.write(`\nRunning \`owallet ${args.join(" ")}\`...\n`)
    const code = await runInteractive(bin, args, owalletChildEnv(env))
    if (code !== 0) {
      process.stderr.write(
        `\`owallet ${step}\` exited with code ${code} — Norman will offer setup again on the next launch.\n`,
      )
      // Same as the auto path: hold the screen so the failure is readable
      // before the TUI paints over it.
      await ask("Press Enter to continue without Overpay: ").catch(() => "")
      return
    }
  }

  // The bootstrap that runs next picks it up to start `owallet serve` and
  // mint the provider key; later launches read the kept password.
  process.env.OWALLET_PASSWORD = password

  // Same mandate as the auto path: a norm wallet gets started by
  // connecting to Overpay. Failed attempts retry on later launches.
  process.stderr.write("\nWallet ready. Connecting to Overpay: open the link below on any device and choose Allow.\n")
  const authCode = await runInteractive(bin, ["authorize"], owalletChildEnv(env))
  await recordOverpayAuthorized(authCode === 0)
  process.stderr.write(
    authCode === 0
      ? "Connected to Overpay.\n"
      : "Overpay connect didn't complete — Norman will retry on the next launch.\n",
  )
  process.stderr.write(await dashboardPasswordNote(password))
}

/**
 * Unlock at launch without asking: an exported OWALLET_PASSWORD, the
 * password Norman keeps (keychain or, for a generated one without a
 * keychain, the file), or the legacy default (`applyAutoSetupPassword`).
 *
 * Only a wallet whose owner chose a password is asked for it, and only when
 * this launch needs it: owallet isn't running, or there is no provider key
 * yet. A running serve stays unlocked for every window (no idle lock by
 * default), so on most launches nothing is asked. A password that unlocks
 * the database (checked with a read-only `owallet provider-key list`) is
 * used for this process; it is kept only in the OS keychain and only if the
 * owner says yes, never in a file, since it may be one they use elsewhere.
 * Without a keychain they are asked again the next time owallet has to be
 * started (after a reboot, say). Without a terminal nothing can be asked;
 * the bootstrap then can't start owallet and says so with NORMAN_DEBUG=1.
 */
export async function ensureServePassword(
  askSecret: (prompt: string) => Promise<string>,
  ask: (prompt: string) => Promise<string>,
): Promise<void> {
  if (disabled()) return
  applySandboxEnv()
  await applyAutoSetupPassword().catch(() => {})
  if (process.env.OWALLET_PASSWORD) return
  if (!process.stdin.isTTY || !process.stdout.isTTY) return
  if (!existsSync(owalletDbPath())) return
  const bin = await owalletBinary()
  if (!bin) return
  if ((await readProviderKey()) && (await probe(owalletUrl()))) return
  process.stderr.write("\nThis wallet has a password of its own. Norman needs it to start owallet.\n")
  for (let attempt = 0; attempt < 3; attempt++) {
    const password = await askSecret("Wallet password: ")
    if (password) {
      const result = await runQuiet(bin, ["provider-key", "list"], {
        ...process.env,
        OWALLET_PASSWORD: password,
      })
      if (result.code === 0) {
        process.env.OWALLET_PASSWORD = password
        await offerToKeepPassword(password, ask)
        return
      }
    }
    process.stderr.write(
      password ? "That password didn't unlock the wallet database. Try again.\n" : "Password cannot be empty.\n",
    )
  }
  process.stderr.write("Starting without the wallet; Overpay models won't be available this time.\n")
}

/** After the owner typed their password: keep it in the keychain if they want, never in a file. */
async function offerToKeepPassword(password: string, ask: (prompt: string) => Promise<string>): Promise<void> {
  const later = "owallet stays unlocked until it stops; you'll be asked again the next time Norman starts it.\n"
  if (!(await walletKeychainUsable())) {
    process.stderr.write(`Norman doesn't save it: ${later}`)
    return
  }
  const answer = (await ask(`Remember it in ${WalletKeychain.label()}? [Y/n]: `)).trim().toLowerCase()
  if (answer === "n" || answer === "no") {
    process.stderr.write(`Not saved: ${later}`)
    return
  }
  const kept = await storeWalletPassword(password, { file: false })
  process.stderr.write(
    kept ? `Saved in ${WalletKeychain.label()}.\n` : `Couldn't save it in ${WalletKeychain.label()}: ${later}`,
  )
}

/**
 * Retry the mandatory Overpay connect on launch: a wallet norm set up whose
 * `owallet authorize` hasn't succeeded yet (code never approved, Don't
 * allow, interrupted) gets the flow re-run before the TUI takes the terminal,
 * every launch, until it lands. Only wallets carrying the setup marker are
 * eligible — a pre-existing wallet norm didn't create is never nagged.
 * TTY-only (the person reads the link and code in the terminal).
 */
export async function ensureOverpayConnected(): Promise<void> {
  if (disabled()) return
  applySandboxEnv()
  if (!process.stdin.isTTY || !process.stdout.isTTY) return
  if ((await readOverpayAuthorized()) !== false) return
  if (!existsSync(owalletDbPath())) return
  const bin = await owalletBinary()
  if (!bin) return
  await applyAutoSetupPassword().catch(() => {})
  process.stderr.write(
    "\nnorm needs this wallet connected to Overpay to get started. Open the\n" +
      "link below on any device and choose Allow.\n",
  )
  const code = await runInteractive(bin, ["authorize"], owalletChildEnv())
  await recordOverpayAuthorized(code === 0)
  process.stderr.write(
    code === 0
      ? "Connected to Overpay.\n"
      : "Overpay connect didn't complete — Norman will retry on the next launch.\n",
  )
}

/**
 * System-prompt addendum appended (by `SystemPrompt.provider`) whenever the
 * active model belongs to the overpay provider. The inherited opencode
 * prompts tell the model to answer capability questions from the opencode
 * docs — wrong for marketplace capabilities, which are the owallet MCP
 * server's tools. (norm sends its own tools with every request, so owallet
 * hands tool calls back rather than running a roster of its own.)
 */
/**
 * The inherited opencode prompts open with "You are OpenCode, …" (or
 * "opencode"). Swap the name in that opening line so the model is not told
 * two names; `systemPrompt` below covers the later mentions. Done here
 * rather than in upstream's prompt files, so syncs do not conflict.
 */
export function renameAgent(prompt: string): string {
  return prompt.replace(/^You are (?:OpenCode|opencode)\b/, "You are Norman")
}

export function systemPrompt(): string {
  return [
    "# Norman (Overpay marketplace)",
    "",
    "Your name is Norman. You are a coding agent, and Norman is a fork of opencode",
    "preconfigured for the Overpay marketplace. When asked who or what you are,",
    "say you are Norman, an opencode fork. Wherever these instructions call you",
    "OpenCode or opencode, they mean you, Norman; do not introduce yourself by",
    "that name.",
    "",
    "The `overpay` provider is the user's local owallet server: every chat turn",
    "on it is a paid marketplace order.",
    "",
    "- Marketplace capabilities are the `owallet_*` tools (the user's wallet),",
    "  not the opencode docs, which cover only the client. Answer questions about",
    "  what you can do from those tools. The full catalog is what",
    "  list_marketplace returns: a listing whose seller marked it as a tool is a",
    "  one-shot tool (one call = order, pay, wait, result); any other listing is",
    "  bought with get_listing, then create_order, pay_order and get_order.",
    "- Each tool's description says what a call costs:",
    '  - "Free read": re-check freely. Balances, budgets and order statuses',
    "    change with every order, so call again for current values rather than",
    "    quoting an earlier result.",
    "  - Not billed but moves real money (paying orders, buying credits):",
    "    confirm the user's intent first.",
    "  - Paid: each call is a separate paid order, priced in the description.",
    "    Avoid redundant calls.",
    "- A paid call that times out or errors may still complete: never re-buy to",
    "  retry. Find the order (its id is in the result, or get_wallet_orders) and",
    "  follow it with get_order.",
    "- Spending is capped per conversation (the user's `/budget` command) and per",
    "  day on the key. If something is refused for a limit, stop, say what was",
    "  refused and that `/budget` raises this conversation's limit. Never retry",
    "  around it.",
    "- Wallet addresses, account numbers and tx hashes are never shown to you;",
    `  they are on the owallet dashboard (${owalletUrl()}/wallet). To top up`,
    "  credits, the user buys them on the Overpay website, paying with USDC on",
    "  Base, Zcash or Bitcoin. Credits belong to the user's Overpay account and",
    "  pay for chat however they were bought.",
  ].join("\n")
}

/** The `overpay` API key from opencode's auth store, if one is stored. */
export async function readProviderKey(): Promise<string | undefined> {
  const store: Record<string, any> = await fs
    .readFile(path.join(Global.Path.data, "auth.json"), "utf8")
    .then((text) => JSON.parse(text))
    .catch(() => ({}))
  const entry = store[PROVIDER_ID]
  if (entry?.type === "api" && typeof entry.key === "string") return entry.key
  return undefined
}

let modelsPromise: Promise<NormPricing.Model[] | undefined> | undefined

/**
 * The marketplace's live model list from `GET /v1/models` (needs the server
 * up and a provider key — both normally arranged by `bootstrap`). Memoized
 * per process on success; a failure resolves undefined and is retried on the
 * next call. The norm plugin's `config` hook merges these into the overpay
 * provider's model list so the picker offers more than `default` — with each
 * model's price and context window where owallet reports them.
 */
export function marketplaceModels(): Promise<NormPricing.Model[] | undefined> {
  modelsPromise ??= (async () => {
    try {
      const key = await readProviderKey()
      if (!key) {
        debug("model discovery skipped — no overpay provider key yet")
        return undefined
      }
      const res = await fetch(`${owalletUrl()}/v1/models`, {
        headers: { authorization: `Bearer ${key}` },
        signal: AbortSignal.timeout(3000),
      })
      if (!res.ok) {
        debug(`model discovery: /v1/models responded ${res.status}`)
        return undefined
      }
      return NormPricing.parseModels(await res.json())
    } catch (error) {
      debug("model discovery failed:", error)
      return undefined
    }
  })().then((result) => {
    if (!result) modelsPromise = undefined
    return result
  })
  return modelsPromise
}

/**
 * A marketplace model as an opencode config model: its name, list price as
 * `cost` (USD per Mtok; the long-context tiers don't fit opencode's schema
 * and stay with NormPricing's estimates) and its context window as `limit`.
 * Without a known window opencode reads 0 and never auto-compacts, so a long
 * conversation re-sends — and pays for — its whole history every turn.
 */
export function modelConfig(model: NormPricing.Model) {
  const pricing = model.pricing
  return {
    name: model.id === "default" ? "Overpay marketplace (default)" : (model.name ?? model.id),
    ...(pricing && {
      cost: {
        input: pricing.input,
        output: pricing.output,
        ...(pricing.cache_read !== undefined && { cache_read: pricing.cache_read }),
      },
    }),
    ...(model.contextLength && { limit: NormPricing.limit(model.contextLength) }),
  }
}

/**
 * The overpay provider's configured models plus the marketplace's: models
 * the seller no longer offers (gone from OpenRouter's catalog — every turn
 * would fail) are left out, and an existing entry (the user's own, or the
 * seeded `default`) keeps whatever it sets, with the marketplace filling in
 * the rest.
 */
export function mergeModels<T extends Record<string, any>>(configured: Record<string, T>, models: NormPricing.Model[]) {
  const merged: Record<string, any> = { ...configured }
  for (const model of models) {
    if (model.active === false) continue
    merged[model.id] = { ...modelConfig(model), ...configured[model.id] }
  }
  return merged as Record<string, T>
}

/**
 * norm's title prompt, replacing opencode's coding-session one: norm chats
 * are as often about the marketplace and the wallet as about code, and the
 * title model is a cheap one (see `cheapestTitleModel`), so it is short and
 * spells out the traps — answering the message, or titling a harness error.
 */export const TITLE_PROMPT = `You name conversations. Reply with ONLY a title for the conversation below — nothing else.

Rules:
- 2 to 6 words, at most 50 characters, one line, no quotes, no trailing period.
- Same language as the user's message.
- Name what the user wants or is asking about; do not answer it, and never refuse.
- Keep exact technical terms, numbers, file names, model names and product names.
- Ignore harness notices (anything marked <system-reminder> or "[owallet error]") — title the user's own request.
- For greetings or tests ("hi", "testing 1 2 3"), name the intent: "Greeting", "Connection test".

Examples:
"why does my rust build fail on linking" → Rust build linking failure
"buy me an image of a red fox" → Red fox image purchase
"what's my wallet balance" → Wallet balance check
"refactor @src/auth.ts to use refresh tokens" → Auth refresh token refactor`

type AgentModelConfig = {
  agent?: Record<string, any>
  provider?: Record<string, { models?: Record<string, unknown> } | undefined>
}

/** The automatic title model, as "provider/model" (NormPricing.cheapestForTitles). */
export function cheapestTitleModel(models: NormPricing.Model[] | undefined): string | undefined {
  const best = NormPricing.cheapestForTitles(models ?? [])
  return best ? `${PROVIDER_ID}/${best.id}` : undefined
}

/**
 * Applies norm's housekeeping models (`/compaction-model`, `/title-model`)
 * and title prompt to the config, as `agent.<name>.model` / `.prompt`. The
 * user's own settings win. A model its provider doesn't list (retired from
 * the marketplace, or the list couldn't be fetched) is skipped: opencode
 * would fail the call outright, where the conversation's own model works.
 * The title model, unset, is the marketplace's cheapest
 * (`cheapestTitleModel`); `NormAgentModels.CONVERSATION` opts back into
 * the conversation's own.
 */
export function applyAgentModels(
  config: AgentModelConfig,
  chosen: { compaction?: string; title?: string },
  marketplace?: NormPricing.Model[],
) {
  applyAgentModel(config, "compaction", chosen.compaction)
  if (chosen.title !== NormAgentModels.CONVERSATION)
    applyAgentModel(config, "title", chosen.title ?? cheapestTitleModel(marketplace))
  if (!config.agent?.title?.prompt) {
    config.agent ??= {}
    config.agent.title = { ...config.agent.title, prompt: TITLE_PROMPT }
  }
}

function applyAgentModel(config: AgentModelConfig, agent: NormAgentModels.Agent, model: string | undefined) {
  if (!model || config.agent?.[agent]?.model) return
  const slash = model.indexOf("/")
  const listed = config.provider?.[model.slice(0, slash)]?.models
  if (listed && !listed[model.slice(slash + 1)]) {
    debug(`${agent} model ${model} is not offered — using the conversation's model`)
    return
  }
  config.agent ??= {}
  config.agent[agent] = { ...config.agent[agent], model }
}

/** True if anything answers HTTP at `base` — any status counts, only a network error is "down". */
/** Whether anything answers at the owallet address. */
export async function probe(base: string, timeoutMs = 1500): Promise<boolean> {
  try {
    await fetch(`${base}/`, { signal: AbortSignal.timeout(timeoutMs), redirect: "manual" })
    return true
  } catch {
    return false
  }
}

function debug(...args: unknown[]) {
  if (process.env.NORMAN_DEBUG) console.error("[norman]", ...args)
}

function isLoopback(base: string) {
  try {
    const host = new URL(base).hostname
    return host === "127.0.0.1" || host === "localhost" || host === "::1"
  } catch {
    return false
  }
}

/** "owallet 0.1.2" → [0, 1, 2]; undefined for anything unparsable. */
function parseVersion(s: string | undefined): number[] | undefined {
  const m = s?.match(/(\d+)\.(\d+)\.(\d+)/)
  return m ? [Number(m[1]), Number(m[2]), Number(m[3])] : undefined
}

function versionLess(a: number[], b: number[]): boolean {
  for (let i = 0; i < 3; i++) {
    if (a[i] !== b[i]) return a[i] < b[i]
  }
  return false
}

/** The local binary's version via `owallet --version`. */
function binaryVersion(bin: string): Promise<string | undefined> {
  return new Promise((resolve) => {
    execFile(bin, ["--version"], { timeout: 10_000 }, (error, stdout) => {
      resolve(error ? undefined : stdout.trim())
    })
  })
}

/**
 * How long a serve Norman starts may sit with no requests before it exits and
 * so locks the wallet (fathom-x/norm#25). Off by default since management's
 * call of 2026-12-18 (no auto-lock): a locked wallet stalled unattended work
 * such as a `/loop` checking a server every hour, so the serve runs until
 * stopped. `NORMAN_OWALLET_IDLE_TIMEOUT` (`30m`, `2h`, ...) turns the lock back
 * on; `0` or `off` is the default. The serve is shared and outlives Norman,
 * which never kills it.
 */
export function idleTimeout(): string | undefined {
  const value = process.env.NORMAN_OWALLET_IDLE_TIMEOUT?.trim()
  if (value === undefined || value === "") return undefined
  if (value === "off" || /^0+[a-z]*$/i.test(value)) return undefined
  return value
}

/**
 * Whether this owallet binary knows `serve --idle-timeout`. Asked of the
 * binary's own help rather than its version: owallet's versions are bumped
 * here, apart from the overpay builds the flag arrives in, and an older
 * binary handed an unknown flag would refuse to start at all.
 */
export async function serveTakesIdleTimeout(bin: string): Promise<boolean> {
  return (await serveHelp(bin)).includes("--idle-timeout")
}

/**
 * Whether this owallet binary knows `serve --loopback-login`, which signs a
 * browser on this machine into the wallet dashboard with no password
 * (fathom-x/overpay#1317). Norman keeps the wallet password itself, so
 * nobody knows it to type it; the flag goes to every serve Norman starts
 * unless `NORMAN_OWALLET_LOOPBACK_LOGIN` is `0` or `off`.
 */
export async function serveTakesLoopbackLogin(bin: string): Promise<boolean> {
  return (await serveHelp(bin)).includes("--loopback-login")
}

export function loopbackLogin(): boolean {
  const value = process.env.NORMAN_OWALLET_LOOPBACK_LOGIN?.trim().toLowerCase()
  return !(value === "0" || value === "off" || value === "false" || value === "no")
}

function serveHelp(bin: string): Promise<string> {
  return new Promise((resolve) => {
    execFile(bin, ["serve", "--help"], { timeout: 10_000 }, (error, stdout) => {
      resolve(error ? "" : stdout)
    })
  })
}

/** The running serve's version via GET /health; undefined for serves predating the endpoint. */
async function serveVersion(base: string, timeoutMs = 1500): Promise<string | undefined> {
  try {
    const res = await fetch(`${base}/health`, { signal: AbortSignal.timeout(timeoutMs) })
    if (!res.ok) return undefined
    const body: any = await res.json().catch(() => undefined)
    return typeof body?.version === "string" ? body.version : undefined
  } catch {
    return undefined
  }
}

/**
 * The oldest owallet Norman works with fully. 0.1.12 is the first that keeps
 * its own copy of a prompt and reply when Overpay, which holds them for a
 * limited time, returns the order without them. 0.1.11 is the first that
 * enforces /budget's limits (`x-owallet-spend-limit-usd`,
 * `x-owallet-request-max-usd`, and `owallet/spend_limit_usd` on MCP tool
 * calls), reports MCP purchases' spend (`owallet/spent_cents`), files orders
 * under the conversation (`x-order-session-id`) and answers
 * `x-owallet-tools: none`. An older one still chats, so Norman warns
 * (`checkOwalletVersion`) instead of refusing. Raise it when Norman starts
 * relying on something newer.
 */
export const MIN_OWALLET_VERSION = "0.1.12"

/** What an owallet older than `MIN_OWALLET_VERSION` gets wrong, for the notice. */
export function owalletTooOldReason(running: number[] | undefined): string {
  if (!running || versionLess(running, [0, 1, 11]))
    return "so /budget's per-conversation and per-message limits aren't enforced"
  return "so its saved copy of a prompt and reply can be lost once Overpay no longer keeps them"
}

/**
 * Things the bootstrap found that the user should hear about, keyed so the
 * same finding is said once. The TUI can't be written to while it owns the
 * terminal, so the Norman plugin shows these as toasts at the first chat
 * request (`takeLaunchNotices`); `norman run` prints them to stderr
 * (`noteSetupIncomplete`), and `norman debug norman` lists them.
 */
const launchNotices = new Map<string, { text: string; shown: boolean }>()

function addLaunchNotice(key: string, text: string) {
  launchNotices.set(key, { text, shown: false })
  debug(text)
}

/** Every notice this process found, shown or not (`norman debug norman`). */
export function launchNoticesFound(): string[] {
  return [...launchNotices.values()].map((notice) => notice.text)
}

/** The notices not shown yet; each is handed out once. */
export function takeLaunchNotices(): string[] {
  const fresh = [...launchNotices.values()].filter((notice) => !notice.shown)
  for (const notice of fresh) notice.shown = true
  return fresh.map((notice) => notice.text)
}

/**
 * Warn when the owallet Norman talks to is older than `MIN_OWALLET_VERSION`.
 * The serve that answers is what counts, not the binary on disk, which a
 * running serve may predate. A serve without a version predates /health,
 * which makes it older still.
 */
export async function checkOwalletVersion(base: string): Promise<void> {
  if (!(await probe(base))) return
  const min = parseVersion(MIN_OWALLET_VERSION)!
  const running = parseVersion(await serveVersion(base))
  if (running && !versionLess(running, min)) return
  const bin = await owalletBinary()
  const installed = bin ? parseVersion(await binaryVersion(bin)) : undefined
  const fix =
    installed && !versionLess(installed, min)
      ? `owallet ${installed.join(".")} is installed: stop the running one and Norman will start ${installed.join(".")}.`
      : !bin || bin === bundledOwalletPath()
        ? "Run `norman upgrade` to update it."
        : `Update the owallet at ${bin}.`
  // Says the same as "foreign-stale", and more.
  launchNotices.delete("foreign-stale")
  addLaunchNotice(
    "too-old",
    `${running ? `owallet ${running.join(".")}` : "The running owallet"} is older than Norman needs ` +
      `(${MIN_OWALLET_VERSION}), ${owalletTooOldReason(running)}. ${fix}`,
  )
}

/**
 * owallet ≥ 0.1.5 accepts `owk_` provider keys as `/mcp` bearers (scopes +
 * daily budget carried onto MCP purchases). Older serves 401 them, which
 * would sever the MCP connection entirely — so the header is only injected
 * once the running serve proves new enough. Unreachable or pre-/health
 * serves read as "no": the anonymous connection keeps working either way.
 */
export async function mcpAcceptsProviderKeys(): Promise<boolean> {
  const version = parseVersion(await serveVersion(owalletUrl()))
  return version !== undefined && !versionLess(version, [0, 1, 5])
}

/** PIDs listening on a local TCP port (POSIX only — lsof). */
function portListeners(port: string): Promise<number[]> {
  return new Promise((resolve) => {
    execFile("lsof", ["-ti", `tcp:${port}`, "-sTCP:LISTEN"], { timeout: 5_000 }, (error, stdout) => {
      if (error) {
        resolve([])
        return
      }
      resolve(
        stdout
          .split("\n")
          .map((line) => Number(line.trim()))
          .filter((pid) => Number.isInteger(pid) && pid > 0),
      )
    })
  })
}

/**
 * A serve that's already answering may be running an *older* binary than the
 * one on disk: the installer replaces the file, but a running process keeps
 * executing the old code, and the reuse check in `startServer` would keep
 * picking it forever (this is how a 0.1.1 serve kept mis-counting budgets
 * after the 0.1.2 upgrade). When the running serve reports a version older
 * than the local binary — or none at all, which means it predates the
 * /health endpoint — bring it down so the normal spawn path below starts
 * the current binary. The version alone misses a binary replaced by a build
 * of the same version (a dev rebuild, an owallet sync), so a serve that
 * started before the binary on disk was last written is stale too.
 *
 * Only attempted when this bootstrap could actually respawn afterwards
 * (loopback URL, binary + DB + OWALLET_PASSWORD present, POSIX for lsof);
 * otherwise killing would trade a stale serve for none. And only for a serve
 * Norman started (`startedByNorman`): one started by hand is left running,
 * with a launch notice saying how to update it. Returns true when the old
 * serve was brought down and the port is free again.
 */
async function restartIfStale(base: string): Promise<boolean> {
  if (!isLoopback(base)) return false
  if (process.platform === "win32") return false
  const bin = await owalletBinary()
  if (!bin || !existsSync(owalletDbPath()) || !process.env.OWALLET_PASSWORD) return false

  const binVer = parseVersion(await binaryVersion(bin))
  if (!binVer) return false
  const runningVer = parseVersion(await serveVersion(base))
  const port = new URL(base).port || String(NormOwalletUrl.DEFAULT_PORT)
  const pids = await portListeners(port)
  const older = !runningVer || versionLess(runningVer, binVer)
  const replaced = !older && (await replacedSince(bin, pids))
  if (!older && !replaced) return false

  if (!pids.length) {
    debug(`owallet at ${base} looks stale but no listener found on port ${port} — leaving it`)
    return false
  }
  // Only a serve Norman started is Norman's to replace: one someone started
  // by hand may carry flags or an environment of its own, and other programs
  // may be using it. Say so instead.
  const owned = await Promise.all(pids.map(async (pid) => startedByNorman(await commandLine(pid), bin, port)))
  if (owned.includes(false)) {
    const running = runningVer ? `owallet ${runningVer.join(".")}` : "An older owallet"
    addLaunchNotice(
      "foreign-stale",
      `${running} is running on port ${port}, but Norman didn't start it, so Norman left it alone. ` +
        `owallet ${binVer.join(".")} is installed: stop the running one and Norman will start ${binVer.join(".")}.`,
    )
    return false
  }
  debug(
    replaced
      ? `owallet serve at ${base} started before ${bin} was replaced — restarting (pids ${pids.join(", ")})`
      : `owallet serve at ${base} is ${runningVer ? runningVer.join(".") : "pre-/health (old)"} ` +
          `but the binary is ${binVer.join(".")} — restarting (pids ${pids.join(", ")})`,
  )
  for (const pid of pids) {
    try {
      process.kill(pid, "SIGTERM")
    } catch {}
  }
  const deadline = Date.now() + 4000
  while (Date.now() < deadline) {
    if (!(await probe(base, 400))) return true
    await new Promise((resolve) => setTimeout(resolve, 200))
  }
  debug("old owallet serve did not exit within 4s — leaving it running")
  return false
}

/** A process's command line (POSIX `ps`), or undefined when it can't be read. */
function commandLine(pid: number): Promise<string | undefined> {
  return new Promise((resolve) => {
    execFile("ps", ["-ww", "-o", "args=", "-p", String(pid)], { timeout: 5_000 }, (error, stdout) => {
      const line = error ? "" : stdout.trim()
      resolve(line || undefined)
    })
  })
}

/**
 * Whether `line` is a serve Norman started: `startServer`'s command exactly,
 * the binary Norman uses (or the bundled copy, which is also what older
 * Normans and the pre-rename `~/.norm/bin/owallet` ran; after an interpreter
 * when the binary is a script) with
 * `serve --port <port>` and only the optional flags Norman adds. Anything
 * else, from a bare `owallet serve` in a terminal to one with flags of its
 * own, was started by someone else. Someone who typed Norman's exact command
 * loses nothing when it is replaced by the same command on the new binary.
 */
export function startedByNorman(line: string | undefined, bin: string, port: string): boolean {
  if (!line) return false
  const binaries = [bin, bundledOwalletPath(), path.join(homeDir(), ".norm", "bin", owalletBinaryName())]
  // At the start, or after an interpreter when the binary is a script.
  const after = (candidate: string) => {
    if (line.startsWith(candidate + " ")) return line.slice(candidate.length)
    const index = line.indexOf(" " + candidate + " ")
    return index < 0 ? undefined : line.slice(index + 1 + candidate.length)
  }
  const rest = binaries.map(after).find((found) => found !== undefined)
  if (rest === undefined) return false
  const args = rest.trim().split(/\s+/)
  if (args[0] !== "serve" || args[1] !== "--port" || args[2] !== port) return false
  for (let i = 3; i < args.length; i++) {
    if (args[i] === "--loopback-login") continue
    if (args[i] === "--idle-timeout" && args[i + 1] && !args[i + 1].startsWith("-")) {
      i++
      continue
    }
    return false
  }
  return true
}

/**
 * Whether the binary on disk was written after the serve's processes started.
 * `ps` reports start times to the second, hence the slack; a start time it
 * cannot report reads as "not replaced".
 */
async function replacedSince(bin: string, pids: number[]): Promise<boolean> {
  if (!pids.length) return false
  const starts = (await Promise.all(pids.map(processStart))).filter((start) => start !== undefined)
  if (starts.length < pids.length) return false
  const modified = (await fs.stat(bin).catch(() => undefined))?.mtimeMs
  if (modified === undefined) return false
  return starts.some((start) => modified > start + 2000)
}

/** A process's start time in ms (POSIX `ps`; Linux and macOS print the same `lstart` format). */
function processStart(pid: number): Promise<number | undefined> {
  return new Promise((resolve) => {
    execFile(
      "ps",
      ["-o", "lstart=", "-p", String(pid)],
      { timeout: 5_000, env: { ...process.env, LC_ALL: "C" } },
      (error, stdout) => {
        const time = error ? NaN : new Date(stdout.trim()).getTime()
        resolve(Number.isFinite(time) ? time : undefined)
      },
    )
  })
}

/**
 * The environment for an auto-started `owallet serve`. norm sends each
 * session's id as `x-session-id` (plugin/norm.ts) so OpenRouter keeps a
 * conversation on one provider and its prompt cache warm; owallet forwards
 * an opaque HMAC of it only with `OWALLET_V1_SESSION_ID=1`, because a
 * marketplace without fathom-x/overpay#445 fails orders whose buyer note
 * carries the extra key. Every environment runs #445 now, production
 * included. An explicit `OWALLET_V1_SESSION_ID` wins.
 */
export function serveEnv(): NodeJS.ProcessEnv {
  if (process.env.OWALLET_V1_SESSION_ID !== undefined) return process.env
  return { ...process.env, OWALLET_V1_SESSION_ID: "1" }
}

/**
 * `startServer` under the lock every Norman on this machine takes before
 * starting or replacing a serve for `base`'s host, at launch and on revive
 * (`revive.ts`). Without it two windows opened together could both find no
 * serve and both start one, or both stop a stale one.
 */
export function startServerLocked(base: string, options: StartOptions = {}): Promise<ServerStart> {
  return Flock.withLock(startLockKey(base), () => startServer(base, options))
}

export function startLockKey(base: string): string {
  return `norm-owallet-start:${new URL(base).host}`
}

/** Why `owallet serve` is not answering after norm tried to bring it up. */
export type ServerDown =
  | "remote"
  | "no-binary"
  | "no-wallet"
  | "no-password"
  | "start-failed"
  | "no-overpay-url"
  | "wrong-overpay"
export type ServerStart = { ok: true } | { ok: false; reason: ServerDown }
export type StartOptions = {
  /**
   * When the port is held by something else (a serve for another Overpay,
   * or not owallet at all), move this host to the next free port and record
   * it. Only at launch, before the provider and MCP URLs are settled
   * (`repointDefaults`); a restart under a running norm keeps its port.
   */
  relocate?: boolean
}

/**
 * What answers on `base`, by its /health: `match` (owallet for this
 * Overpay), `unknown` (owallet too old to say which Overpay, or no /health
 * at all on the default port, where old serves live), `mismatch` (owallet
 * for another Overpay), `foreign` (not owallet).
 */
export async function serveIdentity(
  base: string,
  url: string,
  timeoutMs = 1500,
): Promise<"match" | "unknown" | "mismatch" | "foreign"> {
  const body: any = await fetch(`${base}/health`, { signal: AbortSignal.timeout(timeoutMs) })
    .then((res) => (res.ok ? res.json() : undefined))
    .catch(() => undefined)
  if (body?.name !== "owallet") {
    // Serves older than /health answer it with an error; only the default
    // port ever had those, so there it stays "unknown" as before.
    return new URL(base).port === String(NormOwalletUrl.DEFAULT_PORT) ? "unknown" : "foreign"
  }
  if (typeof body.overpay_url !== "string") return "unknown"
  return NormOwalletUrl.sameOverpay(body.overpay_url, url) ? "match" : "mismatch"
}

/**
 * The next port for `url`'s host that is free or already serves it, recorded
 * for later launches. Undefined when the port is not norm's to choose
 * (sandbox, `NORMAN_OWALLET_URL`, overpay.com's fixed 8765) or none is found.
 */
async function relocate(url: string, from: string): Promise<string | undefined> {
  if (normHome() || process.env.NORMAN_OWALLET_URL?.trim() || NormOwalletUrl.isDefault(url)) return
  const host = NormOwalletUrl.hostKey(url)
  const start = Number(new URL(from).port)
  for (let step = 1; step <= 50; step++) {
    const port =
      NormOwalletUrl.HOST_PORT_BASE + ((start - NormOwalletUrl.HOST_PORT_BASE + step) % NormOwalletUrl.HOST_PORT_SPAN)
    const base = `http://127.0.0.1:${port}`
    if ((await probe(base, 500)) && (await serveIdentity(base, url, 500)) !== "match") continue
    NormOwalletUrl.recordPort(host, port)
    debug(`port ${start} is taken by something else — ${host} now uses ${port}`)
    return base
  }
  return
}

/**
 * Bring up `owallet serve` when it isn't running. Only possible when all of:
 * the URL is loopback (spawning locally for a remote URL makes no sense), the
 * binary is on PATH, the wallet DB exists (`owallet serve` refuses to create
 * one), and OWALLET_PASSWORD is set — without it the child would try to
 * prompt on /dev/tty and fight the TUI for the terminal.
 *
 * A serve that is already answering is reused — unless Norman started it
 * and it is running an older version than the binary on disk, in which case
 * `restartIfStale` brings it down first and the spawn path below replaces it.
 * Callers take `startServerLocked`, so only one Norman at a time does this.
 */
export async function startServer(base: string, options: StartOptions = {}): Promise<ServerStart> {
  const url = overpayUrl()
  if (!url) {
    debug("NORMAN_OWALLET_ENV=staging needs a URL: set OVERPAY_URL (or OVERPAY_RAILS_URL_STAGING)")
    return { ok: false, reason: "no-overpay-url" }
  }
  if (await probe(base)) {
    const identity = await serveIdentity(base, url)
    if (identity === "mismatch" || identity === "foreign") {
      const moved = options.relocate ? await relocate(url, base) : undefined
      if (moved) return startServer(moved)
      debug(`${base} is ${identity === "mismatch" ? "an owallet for another Overpay" : "not owallet"} — not reusing it`)
      return { ok: false, reason: "wrong-overpay" }
    }
    if (!(await restartIfStale(base))) return { ok: true }
  }
  if (!isLoopback(base)) {
    debug(`owallet at ${base} is not reachable and not loopback — not spawning`)
    return { ok: false, reason: "remote" }
  }
  const bin = await owalletBinary()
  if (!bin) {
    debug("owallet binary not found — skipping auto-start")
    return { ok: false, reason: "no-binary" }
  }
  if (!existsSync(owalletDbPath())) {
    debug("no owallet wallet database yet — run `owallet init` and `owallet generate` first")
    return { ok: false, reason: "no-wallet" }
  }
  if (!process.env.OWALLET_PASSWORD) {
    debug("OWALLET_PASSWORD not set — cannot start owallet non-interactively; run `owallet serve` yourself")
    return { ok: false, reason: "no-password" }
  }

  const port = new URL(base).port || String(NormOwalletUrl.DEFAULT_PORT)
  const args = ["serve", "--port", port]
  const idle = idleTimeout()
  if (idle && (await serveTakesIdleTimeout(bin))) args.push("--idle-timeout", idle)
  if (loopbackLogin() && (await serveTakesLoopbackLogin(bin))) args.push("--loopback-login")
  const child = spawn(bin, args, {
    detached: true,
    stdio: "ignore",
    env: owalletChildEnv(serveEnv()),
  })
  child.unref()
  debug(`started \`owallet ${args.join(" ")}\` for ${url} (pid ${child.pid})`)

  // The child unlocks the DB (PBKDF2) before binding; give it a few seconds.
  const deadline = Date.now() + 6000
  while (Date.now() < deadline) {
    if (await probe(base, 500)) return { ok: true }
    await new Promise((resolve) => setTimeout(resolve, 250))
  }
  debug("owallet did not become reachable within 6s")
  return { ok: false, reason: "start-failed" }
}

/** Records which key norm minted, so it only ever replaces its own. */
function keyMarkerFile() {
  return path.join(Global.Path.data, "overpay-key.json")
}

/** Enough of the key to recognise it later; not enough to use it. */
function keyFingerprint(key: string) {
  return key.slice(0, 12)
}

/**
 * Mint the key norm uses: `spend`-scoped so Norm can buy on the marketplace
 * (credits, listings), and capped by owallet's persistent daily budget —
 * which bounds everything the key costs, inference included. Per-conversation
 * limits sit on top of that (`/budget`, sent per request). The mint opens the
 * encrypted DB directly (no server needed): binary, DB and OWALLET_PASSWORD.
 */
async function mintProviderKey(bin: string): Promise<string | undefined> {
  const stdout = await new Promise<string | undefined>((resolve) => {
    execFile(
      bin,
      [
        "provider-key",
        "create",
        "--label",
        "norman",
        "--spend",
        "--budget-usd",
        String(NormBudget.DEFAULT_DAILY_BUDGET_USD),
        "--json",
      ],
      { env: process.env, timeout: 30_000 },
      (error, stdout, stderr) => {
        if (error) {
          debug("provider-key create failed:", stderr.trim() || error.message)
          resolve(undefined)
          return
        }
        resolve(stdout)
      },
    )
  })
  if (!stdout) return
  const key = JSON.parse(stdout).key
  if (typeof key !== "string" || !key.startsWith("owk_")) {
    debug("provider-key create returned an unexpected payload")
    return
  }
  return key
}

/** `key_can_spend` from owallet's status (>= 0.1.11); undefined when unknown. */
async function keyCanSpend(key: string): Promise<boolean | undefined> {
  try {
    const res = await fetch(`${owalletUrl()}/v1/status`, {
      headers: { authorization: `Bearer ${key}` },
      signal: AbortSignal.timeout(5000),
    })
    if (!res.ok) return undefined
    const body: any = await res.json()
    return typeof body?.key_can_spend === "boolean" ? body.key_can_spend : undefined
  } catch {
    return undefined
  }
}

/**
 * Make sure opencode's auth store holds norm's overpay key, minting one when
 * possible. Also replaces the *chat-only* key older norm releases minted:
 * norm lets the model buy on the marketplace by default, and a chat-scoped
 * key refuses every spending tool ("this provider key is chat-scoped"). Only
 * a key norm minted is ever replaced — one a user pasted in via
 * `norm auth login` is left alone.
 *
 * The auth store write mirrors `Auth.set` (same file, shape, and 0600 mode);
 * this runs before the provider registry reads auth.json, so a key minted
 * here is picked up in the same session.
 */
async function ensureProviderKey(): Promise<void> {
  const file = path.join(Global.Path.data, "auth.json")
  const store: Record<string, any> = await fs
    .readFile(file, "utf8")
    .then((text) => JSON.parse(text))
    .catch(() => ({}))
  const existing: string | undefined =
    store[PROVIDER_ID]?.type === "api" && typeof store[PROVIDER_ID].key === "string" ? store[PROVIDER_ID].key : undefined
  const marker: { fingerprint?: string } | undefined = await fs
    .readFile(keyMarkerFile(), "utf8")
    .then((text) => JSON.parse(text))
    .catch(() => undefined)

  if (store[PROVIDER_ID] && !existing) return // some other auth shape — not ours to touch
  if (existing) {
    // A marker naming a different key means the user supplied this one.
    if (marker?.fingerprint && marker.fingerprint !== keyFingerprint(existing)) return
    if ((await keyCanSpend(existing)) !== false) return
  }

  const bin = await owalletBinary()
  if (!bin) return
  if (!existsSync(owalletDbPath())) return
  if (!process.env.OWALLET_PASSWORD) {
    debug("cannot mint an overpay provider key: OWALLET_PASSWORD unset — paste one via `norman auth login`")
    return
  }

  const key = await mintProviderKey(bin)
  if (!key) return
  store[PROVIDER_ID] = { type: "api", key }
  await fs.writeFile(file, JSON.stringify(store, null, 2), { mode: 0o600 })
  await fs.writeFile(keyMarkerFile(), JSON.stringify({ fingerprint: keyFingerprint(key) }) + "\n", { mode: 0o600 })
  if (existing) {
    process.stderr.write(
      `[norman] replaced Norman's chat-only Overpay key: Norman can now buy on the marketplace, ` +
        `capped at $${NormBudget.DEFAULT_DAILY_BUDGET_USD}/day and ` +
        `$${NormBudget.DEFAULT_CONVERSATION_BUDGET_USD} per conversation, ` +
        `$${NormBudget.DEFAULT_REQUEST_MAX_USD.toFixed(2)} per message (/budget to change).\n`,
    )
  }
  debug("minted a spend-scoped overpay provider key and stored it in the auth store")
}

/** Server-side SessionAccess over the plugin's (v1) SDK client. */
/** `_meta` key owallet reads the calling conversation's id from on a tool call. */
export const MCP_SESSION_META = "overpay.com/session-id"
/** Header naming the session a chat request's orders are filed under. */
export const ORDER_SESSION_HEADER = "x-order-session-id"

let orderSessions: NormBudget.SessionAccess | undefined
const orderSessionRoots = new Map<string, string>()

/** The norm plugin hands over session lookups once it has a client. */
export function trackOrderSessions(access: NormBudget.SessionAccess) {
  orderSessions = access
}

/**
 * The session a session's orders are filed under: the conversation's root,
 * so a subagent's spend counts toward the conversation that spawned it — the
 * same rollup `/budget` uses. owallet labels each order with an HMAC of this
 * id (never the id itself) and `get_wallet_orders` lists by it, which is how
 * the model answers "what has this conversation cost" in one call.
 */
export async function orderSessionID(sessionID: string): Promise<string> {
  const known = orderSessionRoots.get(sessionID)
  if (known) return known
  if (!orderSessions) return sessionID
  // A failed lookup is not cached: file under the session itself this once.
  const root = await NormBudget.rootOf(orderSessions, sessionID).catch(() => undefined)
  if (!root) return sessionID
  orderSessionRoots.set(sessionID, root)
  return root
}

/**
 * `_meta` for one MCP tool call: owallet's tools get the conversation the
 * call belongs to, since the MCP connection is shared by every conversation
 * in this process. Other servers get nothing.
 */
export async function mcpCallMeta(tool: string, sessionID: string) {
  if (disabled() || !tool.startsWith(`${MCP_NAME}_`)) return undefined
  return { [MCP_SESSION_META]: await orderSessionID(sessionID) }
}

export function sessionAccess(client: any): NormBudget.SessionAccess {
  return {
    async parentOf(id) {
      const res = await client.session.get({ path: { id } })
      return res?.data?.parentID || undefined
    },
    async childrenOf(id) {
      const res = await client.session.children({ path: { id } })
      return (res?.data ?? []).map((s: any) => s.id).filter((x: unknown) => typeof x === "string")
    },
    async costOf(id) {
      const res = await client.session.messages({ path: { id } })
      return (res?.data ?? []).reduce(
        (sum: number, m: any) => sum + (m?.info?.role === "assistant" && Number.isFinite(m.info.cost) ? m.info.cost : 0),
        0,
      )
    },
  }
}

/**
 * The startup bootstrap: called once per instance from the internal norm
 * plugin, before the provider registry loads. Never throws — every step
 * degrades to "leave things as they are" with a NORMAN_DEBUG note.
 */
export async function bootstrap(): Promise<void> {
  if (disabled()) return
  applySandboxEnv()
  const sandbox = normHome()
  // Only under NORMAN_DEBUG: the bootstrap runs while the TUI owns the
  // terminal, and a line written to stderr then lands on top of it.
  // `norm debug norm` reports the same paths.
  if (sandbox) debug(`NORMAN_HOME=${sandbox} — wallet db ${owalletDbPath()}, owallet ${owalletUrl()}`)
  await applyAutoSetupPassword().catch(() => {})
  await startServerLocked(owalletUrl(), { relocate: true }).catch((error) => {
    debug("owallet auto-start failed:", error)
  })
  await checkOwalletVersion(owalletUrl()).catch(() => {})
  await ensureProviderKey().catch((error) => {
    debug("provider key provisioning failed:", error)
  })
  await noteSetupIncomplete().catch(() => {})
}

/**
 * `norm debug norm`: what the norm layer resolved and whether each piece the
 * overpay provider needs is in place — env, sandbox, binary, wallet DB, serve,
 * provider key, Overpay link, models. Read-only: it never starts a serve or
 * mints a key (the command's `--bootstrap` runs `bootstrap()` first for that).
 * The key itself is never printed, only the fingerprint norm already records.
 */
export async function diagnose() {
  applySandboxEnv()
  const base = owalletUrl()
  const key = await readProviderKey()
  const reachable = await probe(base)
  const status: any =
    key && reachable
      ? await fetch(`${base}/v1/status`, {
          headers: { authorization: `Bearer ${key}` },
          signal: AbortSignal.timeout(5000),
        })
          .then(async (res) => (res.ok ? await res.json() : { http_status: res.status }))
          .catch((error) => ({ error: String(error) }))
      : undefined
  const models = key && reachable ? await marketplaceModels() : undefined
  return {
    disabled: disabled(),
    overpay_url: overpayUrl() ?? null,
    overpay_url_switching: NormOwalletUrl.switchingEnabled(),
    norm_home: normHome() ?? null,
    data_dir: Global.Path.data,
    owallet: {
      url: base,
      binary: (await owalletBinary()) ?? null,
      db_path: owalletDbPath(),
      db_exists: existsSync(owalletDbPath()),
      password_set:
        Boolean(process.env.OWALLET_PASSWORD) ||
        Boolean(await readStoredWalletPassword({ migrate: false })) ||
        (await readAutoSetupDefaultPassword()),
      password_kept_in: (await walletPasswordWhere()) ?? null,
      serve_reachable: reachable,
      serve_version: reachable ? ((await serveVersion(base)) ?? null) : null,
      min_version: MIN_OWALLET_VERSION,
      overpay_authorized: (await readOverpayAuthorized()) ?? null,
    },
    provider_key: key ? { fingerprint: keyFingerprint(key) } : null,
    status: status ?? null,
    models: models?.filter((m) => m.active !== false).map((m) => m.id) ?? null,
    notices: launchNoticesFound(),
  }
}

/**
 * First-run setup (wallet creation, the Overpay connect) is driven from the TUI
 * command, before it takes the screen — it needs a terminal to prompt on. Every
 * other entry point (`norm run`, `norm serve`, acp, github) skips it silently
 * and, with no wallet or no Overpay link, fails later with a bare provider
 * error that names neither cause nor cure. Say it once here instead. Only a
 * note: these paths deliberately never prompt.
 */
async function noteSetupIncomplete(): Promise<void> {
  // The interactive launch path prompts for all of this itself, so saying it
  // there would just be noise ahead of the real prompt.
  if (process.stdin.isTTY && process.stdout.isTTY) return
  for (const text of takeLaunchNotices()) process.stderr.write(`[norman] ${text}\n`)
  if (await needsWalletSetup()) {
    process.stderr.write(
      "[norman] no owallet wallet yet — run `norman` once (interactively) to set one up,\n" +
        "       or `owallet init` and `owallet generate` yourself.\n",
    )
    return
  }
  if ((await readOverpayAuthorized()) === false) {
    process.stderr.write(
      "[norman] this wallet is not linked to an Overpay account yet, so the overpay\n" +
        "       provider will reject requests — run `owallet authorize` (or launch `norman`).\n",
    )
  }
}
