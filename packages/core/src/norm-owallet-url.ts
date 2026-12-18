import "./norm-env"
export * as NormOwalletUrl from "./norm-owallet-url"

import path from "path"
import { mkdirSync, readFileSync, writeFileSync } from "fs"
import { Global } from "./global"

// Where norm finds its owallet serve, and which Overpay that serve talks to.
// Shared by the server-side norm layer (src/norm/norm.ts, which starts the
// serve) and the TUI's owallet widget (which polls it); a hand-kept copy in
// the TUI once lagged behind and polled the wrong port.
//
// One variable picks the marketplace: OVERPAY_URL, defaulting to
// overpay.com. Each Overpay host gets its own local port, so serves for
// different hosts run side by side and a launch never reuses another host's:
//
// - overpay.com keeps owallet's traditional 8765;
// - any other host gets a port in 9800-10799 derived from a hash of its
//   host, stable across launches and machines;
// - if that port is taken by something else, the norm bootstrap moves to the
//   next free one and records it here (`owallet-ports.json` in norm's data
//   dir), and every later launch reuses the recorded port.
//
// Before reusing a running serve, norm checks the Overpay it reports on
// /health (`Norm.startServer`).

declare global {
  /** Build-time switch (script/build.ts, `NORMAN_OVERPAY_URL=on|off`); see `switchingEnabled`. */
  const NORMAN_OVERPAY_URL_ENABLED: boolean
}

export const DEFAULT_OVERPAY_URL = "https://overpay.com"

/**
 * Whether this build lets the user choose the Overpay (`OVERPAY_URL` and the
 * older variables below). A compiled norm takes it from the build
 * (`NORMAN_OVERPAY_URL=on|off`, decided per target in script/build.ts); a
 * build with it off always talks to overpay.com, whatever the environment
 * says. Running from source, it is on. Read on every call, so a test can set
 * `globalThis.NORMAN_OVERPAY_URL_ENABLED`.
 */
export function switchingEnabled(): boolean {
  return typeof NORMAN_OVERPAY_URL_ENABLED === "boolean" ? NORMAN_OVERPAY_URL_ENABLED : true
}
export const DEFAULT_PORT = 8765

// Above the sandbox range (8800-9799), so the two never meet.
export const HOST_PORT_BASE = 9800
export const HOST_PORT_SPAN = 1000
const SANDBOX_PORT_BASE = 8800
const SANDBOX_PORT_SPAN = 1000

function clean(value: string | undefined) {
  const trimmed = value?.trim()
  return trimmed ? trimmed.replace(/\/+$/, "") : undefined
}

/**
 * The Overpay norm talks to. `OVERPAY_URL` wins. Without it, the variables a
 * flagless `owallet` reads for itself (`OVERPAY_RAILS_URL_PROD`, then
 * `OVERPAY_RAILS_URL`), so norm and the serve it starts agree; then
 * overpay.com.
 *
 * `NORMAN_OWALLET_ENV=staging|dev` is the old way of choosing and still works
 * for now: staging takes `OVERPAY_RAILS_URL_STAGING`, dev
 * `OVERPAY_RAILS_URL_DEV` or localhost:3001. Staging has no built-in URL, so
 * without one this returns undefined and norm refuses to start a serve
 * rather than guess.
 *
 * In a build with switching off (`switchingEnabled`) it is always
 * overpay.com.
 */
export function overpayUrl(): string | undefined {
  if (!switchingEnabled()) return DEFAULT_OVERPAY_URL
  const explicit = clean(process.env.OVERPAY_URL)
  if (explicit) return explicit
  const legacy = process.env.NORMAN_OWALLET_ENV
  if (legacy === "staging") return clean(process.env.OVERPAY_RAILS_URL_STAGING)
  if (legacy === "dev") return clean(process.env.OVERPAY_RAILS_URL_DEV) ?? "http://localhost:3001"
  return clean(process.env.OVERPAY_RAILS_URL_PROD) ?? clean(process.env.OVERPAY_RAILS_URL) ?? DEFAULT_OVERPAY_URL
}

/** "https://Staging.Example/" → "staging.example"; the port stays when not the scheme's default. */
export function hostKey(url: string): string {
  try {
    return new URL(url).host.toLowerCase()
  } catch {
    return url.toLowerCase()
  }
}

/** Whether two Overpay URLs name the same marketplace (scheme, host and port). */
export function sameOverpay(a: string, b: string): boolean {
  try {
    return new URL(a).origin === new URL(b).origin
  } catch {
    return clean(a) === clean(b)
  }
}

export function isDefault(url: string): boolean {
  return sameOverpay(url, DEFAULT_OVERPAY_URL)
}

/** djb2: the same text always gives the same number. */
function hash(text: string): number {
  let h = 5381
  for (let i = 0; i < text.length; i++) h = ((h * 33) ^ text.charCodeAt(i)) >>> 0
  return h
}

/** The port a host gets before any collision moves it. */
export function hashedPort(host: string): number {
  return HOST_PORT_BASE + (hash(host) % HOST_PORT_SPAN)
}

/**
 * The port a sandboxed owallet serves on: derived from the `NORMAN_HOME` root,
 * so it is stable across launches and distinct per sandbox. A sandbox must
 * not default to the ordinary port, or norm would reuse the real wallet's
 * running serve.
 */
export function sandboxPort(root: string): number {
  return SANDBOX_PORT_BASE + (hash(root) % SANDBOX_PORT_SPAN)
}

/** `NORMAN_HOME`, made absolute, or undefined when unset. */
export function normHome(): string | undefined {
  const value = process.env.NORMAN_HOME?.trim()
  return value ? path.resolve(value) : undefined
}

function portsFile() {
  return path.join(Global.Path.data, "owallet-ports.json")
}

function readPorts(): Record<string, number> {
  try {
    const parsed = JSON.parse(readFileSync(portsFile(), "utf8"))
    return parsed && typeof parsed === "object" && !Array.isArray(parsed) ? parsed : {}
  } catch {
    return {}
  }
}

/** The port recorded for a host after a collision, if any. */
export function recordedPort(host: string): number | undefined {
  const port = readPorts()[host]
  return Number.isInteger(port) && port > 0 && port < 65536 ? port : undefined
}

/** Remember the port a host's serve ended up on. The hashed port is never recorded: it needs no record. */
export function recordPort(host: string, port: number): void {
  const ports = readPorts()
  if (port === hashedPort(host)) delete ports[host]
  else ports[host] = port
  mkdirSync(path.dirname(portsFile()), { recursive: true })
  writeFileSync(portsFile(), JSON.stringify(ports, null, 2) + "\n")
}

/** The local port for an Overpay URL, before checking what answers there. */
export function portFor(url: string | undefined): number {
  // Legacy staging with no URL: a port of its own, and the bootstrap refuses to start it.
  if (!url) return hashedPort("staging")
  if (isDefault(url)) return DEFAULT_PORT
  const host = hostKey(url)
  return recordedPort(host) ?? hashedPort(host)
}

/**
 * Base URL of the owallet serve. A `NORMAN_HOME` sandbox always uses its own
 * port: a leftover exported `NORMAN_OWALLET_URL` is how a "sandboxed" norm once
 * ended up on the real wallet's serve. Otherwise `NORMAN_OWALLET_URL` pins it,
 * and without that the port comes from the Overpay URL.
 */
export function owalletUrl(): string {
  const root = normHome()
  if (root) return `http://127.0.0.1:${sandboxPort(root)}`
  const pinned = clean(process.env.NORMAN_OWALLET_URL)
  if (pinned) return pinned
  return `http://127.0.0.1:${portFor(overpayUrl())}`
}

/**
 * Environment for an `owallet` child, so it talks to the same Overpay as
 * norm. A flagless owallet is its built-in "prod" config, which replaces
 * the plain `OVERPAY_RAILS_URL` with `OVERPAY_RAILS_URL_PROD` at startup,
 * so both are set.
 */
export function childEnv(base: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  const url = overpayUrl()
  if (!url) return base
  return { ...base, OVERPAY_RAILS_URL: url, OVERPAY_RAILS_URL_PROD: url }
}

/** What to put in front of an `owallet` command shown to the user, so it reaches the same Overpay. */
export function cliPrefix(): string {
  const url = overpayUrl()
  return !url || isDefault(url) ? "" : `OVERPAY_RAILS_URL_PROD=${url} `
}
