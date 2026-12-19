/**
 * The OS credential store, for the wallet password: the macOS Keychain, the
 * Secret Service (GNOME Keyring, KWallet) on Linux, or the Windows Credential
 * Manager, through Bun's `Bun.secrets`. A password kept there is encrypted
 * under the user's login and is not readable by anything that can only read
 * files, unlike the plain `norman-password` file Norman used before.
 *
 * Not every machine has one: a Linux server without D-Bus or libsecret has
 * none, and on any machine it can be locked or refuse. Every call here
 * swallows that and reports it, so callers can fall back without asking.
 * `NORMAN_KEYCHAIN=0` turns it off.
 */
export const SERVICE = "norman-owallet"

export interface Store {
  get(name: string): Promise<string | null>
  set(name: string, value: string): Promise<void>
  delete(name: string): Promise<boolean>
}

let override: Store | null | undefined

/** Tests: an in-memory store, `null` for none, `undefined` for the real one. */
export function setForTest(store: Store | null | undefined) {
  override = store
}

function bunStore(): Store | null {
  const secrets = (globalThis as any).Bun?.secrets
  if (!secrets?.get) return null
  return {
    get: (name) => secrets.get({ service: SERVICE, name }),
    set: (name, value) => secrets.set({ service: SERVICE, name, value }),
    delete: (name) => secrets.delete({ service: SERVICE, name }),
  }
}

function store(): Store | null {
  if (override !== undefined) return override
  if (process.env.NORMAN_KEYCHAIN === "0") return null
  return bunStore()
}

/** The value kept under `name`; `null` when there is none, `undefined` when there is no usable store. */
export async function get(name: string): Promise<string | null | undefined> {
  const s = store()
  if (!s) return undefined
  try {
    return (await s.get(name)) || null
  } catch {
    return undefined
  }
}

/** Keep `value` under `name`. True only when it was stored and reads back. */
export async function set(name: string, value: string): Promise<boolean> {
  const s = store()
  if (!s) return false
  try {
    await s.set(name, value)
    return (await s.get(name)) === value
  } catch {
    return false
  }
}

export async function remove(name: string): Promise<void> {
  await store()
    ?.delete(name)
    .catch(() => false)
}

/** What the store is called on this platform, for prompts. */
export function label(): string {
  if (process.platform === "darwin") return "the macOS Keychain"
  if (process.platform === "win32") return "the Windows Credential Manager"
  return "your system keyring"
}

export * as WalletKeychain from "./keychain"
